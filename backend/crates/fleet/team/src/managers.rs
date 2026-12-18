//! Team 管理令牌的选择、恢复与所有者记录维护
//!
//! 对应原 `server/index.mjs`：
//! - 649-655 `workspaceTokenFor` -> `workspace_token_for`
//! - 657-666 `teamTokenDetails` -> `team_token_details`
//! - 668-702 `teamManagerContexts` -> `team_manager_contexts`
//! - 704-706 `teamManagerContext` -> `team_manager_context`
//! - 708-718 `teamHasManagementPath` -> `team_has_management_path`
//! - 720-730 `withTeamManager`：不提供，调用方按规则展开循环
//! - 732-745 `teamOwnerCandidateChildren` -> `team_owner_candidate_children`
//! - 747-856 `recoverTeamManagerToken` -> `recover_team_manager_token`
//! - 857-875 `saveWorkspaceToken` -> `save_workspace_token`
//! - 3414-3430 `accessTokenFromSessionPayload` -> `access_token_from_session_payload`
//! - 3432-3441 `childIsWorkspaceOwner` -> `child_is_workspace_owner`
//! - 3443-3451 `childMatchesKnownTeamOwner` -> `child_matches_known_team_owner`
//! - 3453-3498 `upsertTeamOwnerFromChild` -> `upsert_team_owner_from_child`
//! - 3500-3509 `removeTeamOwnerForChild` -> `remove_team_owner_for_child`
//!
//! 对象级助手（接收调用方手里的 `&Value` / `&mut Value`）：
//! `workspace_token_for`、`save_workspace_token`、`upsert_team_owner_from_child`、
//! `remove_team_owner_for_child`、`child_is_workspace_owner`、`child_matches_known_team_owner`。
//! `team_owner_candidate_children` 返回子号 ID 列表。

use std::cmp::Reverse;

use serde_json::{Value, json};

use crate::{
    auth,
    core::{Ctx, State},
    gateway,
    json::{
        arr, at, flag, int, lower, lower_at, ms_at, now_iso, now_ms, object_at, ok, s, set, status,
        text, text_of, truthy,
    },
    model, policy, rs, sync, upstream,
};

const MANAGER_RECOVERY_COOLDOWN_MS: i64 = 900_000;
const EXPIRY_MARGIN_MS: i64 = 30_000;

/// 管理者调用失败后是否换下一个候选：
/// 401/403/429/5xx 总是重试；没有拿到响应（状态 0：传输失败、超时或缺少令牌）只有只读查询才换下一个。
pub(crate) fn manager_retryable(result: &Value, read_only: bool) -> bool {
    if ok(result) {
        return false;
    }
    let status_code = if int(result, "upstreamStatus") == Some(0) {
        0
    } else {
        status(result)
    };
    if matches!(status_code, 401 | 403 | 429) || (500..=599).contains(&status_code) {
        return true;
    }
    status_code == 0 && read_only
}

pub(crate) fn mother_is_banned(mother: &Value) -> bool {
    matches!(s(mother, "status"), "banned")
        || s(mother, "banStatus") == "banned"
        || s(mother, "accountStatus") == "banned"
        || s(mother, "recoveryBlocked") == "account_banned"
}

pub(crate) fn review_required() -> Value {
    json!({"ok":false,"status":409,"code":"ban_review","skipped":true,"checked":0,"message":"授权返回停用提示，账号身份待核实，已暂停自动操作"})
}

pub(crate) fn needs_ban_review(record: &Value) -> bool {
    s(at(record, "authorizationResult"), "status") == "ban_review"
}

pub(crate) fn identity_blocked(st: &State, mother: &Value, record: &Value) -> bool {
    let email = lower_at(record, "email");
    needs_ban_review(record)
        || mother_is_banned(record)
        || gateway::summary_banned(at(record, "gateway"))
        || ((mother_is_banned(mother) || needs_ban_review(mother))
            && (email.is_empty() || email == lower_at(mother, "email")))
        || (!email.is_empty()
            && st.children.iter().any(|child| {
                lower_at(child, "email") == email
                    && (gateway::child_banned(child) || needs_ban_review(child))
            }))
}

/// 返回按令牌到期时间降序排列的可用管理者上下文。
/// `mother_id` 是母号本地记录 ID；`exclude_email` 非空时排除该邮箱的管理者。
pub(crate) fn team_manager_contexts(
    st: &State,
    mother_id: &str,
    exclude_email: &str,
) -> Vec<Value> {
    let Some(mother) = st.mother(mother_id) else {
        return Vec::new();
    };
    let account = at(mother, "accountId");
    let workspace_id = if truthy(account) {
        text_of(account)
    } else {
        text(mother, "team")
    };
    if workspace_id.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let mut primary = mother.clone();
    set(&mut primary, "source", json!("team_primary"));
    candidates.push(primary);
    for owner in arr(mother, "ownerAccounts") {
        let mut candidate = owner.clone();
        set(&mut candidate, "source", json!("team_owner"));
        candidates.push(candidate);
    }
    let team_id = text(mother, "team");
    for child in &st.children {
        if sync::child_is_banned(child) {
            continue;
        }
        if !model::is_child_member_of_team(child, &team_id)
            || (!child_is_workspace_owner(child, mother)
                && !child_matches_known_team_owner(child, mother))
        {
            continue;
        }
        let Some(token) = workspace_token_for(child, &workspace_id) else {
            continue;
        };
        if text(&token, "accessToken").is_empty() {
            continue;
        }
        candidates.push(json!({
            "accessToken": at(&token, "accessToken").clone(),
            "expiresAt": at(&token, "expiresAt").clone(),
            "email": at(child, "email").clone(),
            "deviceId": at(child, "deviceId").clone(),
            "cookie": at(child, "cookie").clone(),
            "source": "free_account_team_owner",
        }));
    }
    let mut usable: Vec<Value> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let token = text(&candidate, "accessToken");
            let details = team_token_details(&token, &workspace_id)?;
            let mut merged = candidate;
            if let Some(object) = details.as_object() {
                for (key, value) in object {
                    set(&mut merged, key, value.clone());
                }
            }
            Some(merged)
        })
        .collect();
    // 到期时间晚的在前；没有到期时间的排在后面并保持原顺序。
    usable.retain(|candidate| !identity_blocked(st, mother, candidate));
    usable.sort_by_key(|item| {
        let expiry = ms_at(at(item, "claims"), "expiresAt");
        (expiry.is_none(), Reverse(expiry.unwrap_or_default()))
    });
    let exclude = lower(exclude_email);
    usable
        .into_iter()
        .map(|selected| {
            let mut context = mother.clone();
            set(
                &mut context,
                "accessToken",
                at(&selected, "accessToken").clone(),
            );
            let device = if truthy(at(&selected, "deviceId")) {
                at(&selected, "deviceId").clone()
            } else {
                at(mother, "deviceId").clone()
            };
            set(&mut context, "deviceId", device);
            let cookie = if truthy(at(&selected, "cookie")) {
                at(&selected, "cookie").clone()
            } else {
                at(mother, "cookie").clone()
            };
            set(&mut context, "cookie", cookie);
            set(
                &mut context,
                "managerSource",
                at(&selected, "source").clone(),
            );
            let email = if truthy(at(&selected, "email")) {
                at(&selected, "email").clone()
            } else if truthy(at(mother, "email")) {
                at(mother, "email").clone()
            } else {
                json!("")
            };
            set(&mut context, "managerEmail", email);
            context
        })
        .filter(|context| exclude.is_empty() || lower_at(context, "managerEmail") != exclude)
        .collect()
}

/// 对应原 `workspaceTokenFor`（649-655）
pub(crate) fn workspace_token_for(child: &Value, workspace_id: &str) -> Option<Value> {
    if child.is_null() || workspace_id.is_empty() {
        return None;
    }
    let stored = at(at(child, "workspaceTokens"), workspace_id);
    let legacy =
        model::membership_for(child, workspace_id).map(|entry| at(entry, "teamAccessToken"));
    let raw = if truthy(at(stored, "accessToken")) {
        Some(at(stored, "accessToken"))
    } else {
        legacy
    };
    let token = raw.map(text_of).unwrap_or_default();
    if token.is_empty() {
        return None;
    }
    let mut record = if stored.is_object() {
        stored.clone()
    } else {
        json!({})
    };
    set(&mut record, "accessToken", json!(token));
    Some(record)
}

/// 对应原 `teamTokenDetails`（657-666）
pub(crate) fn team_token_details(access_token: &str, workspace_id: &str) -> Option<Value> {
    let token = access_token.trim();
    let target = workspace_id.trim();
    if token.is_empty() || target.is_empty() {
        return None;
    }
    let claims = upstream::access_token_claims(token);
    if s(&claims, "accountId") != target {
        return None;
    }
    if let Some(expires_at) = ms_at(&claims, "expiresAt")
        && expires_at <= now_ms().saturating_add(EXPIRY_MARGIN_MS)
    {
        return None;
    }
    Some(json!({ "accessToken": token, "claims": claims }))
}

/// 对应原 `teamManagerContext`（704-706）；`mother_id` 是母号本地记录 ID。
pub(crate) fn team_manager_context(st: &State, mother_id: &str) -> Option<Value> {
    team_manager_contexts(st, mother_id, "").into_iter().next()
}

/// 对应原 `teamHasManagementPath`（708-718）；`mother_id` 是母号本地记录 ID。
pub(crate) fn team_has_management_path(st: &State, mother_id: &str) -> bool {
    let Some(mother) = st.mother(mother_id) else {
        return false;
    };
    if !truthy(at(mother, "accountId")) {
        return false;
    }
    if team_manager_context(st, mother_id).is_some() {
        return true;
    }
    if std::iter::once(mother)
        .chain(arr(mother, "ownerAccounts"))
        .any(|record| has_credential(record) && !identity_blocked(st, mother, record))
    {
        return true;
    }
    let team_id = text(mother, "team");
    st.children.iter().any(|child| {
        model::is_child_member_of_team(child, &team_id)
            && (child_is_workspace_owner(child, mother)
                || child_matches_known_team_owner(child, mother))
            && !identity_blocked(st, mother, child)
            && has_credential(child)
    })
}

/// 该 Team 是否还有未封禁的子号管理员（被设为所有者的子号）。
pub(crate) fn team_has_unbanned_admin(st: &State, mother_id: &str) -> bool {
    let Some(mother) = st.mother(mother_id) else {
        return false;
    };
    let team = text(mother, "team");
    st.children.iter().any(|child| {
        let id = text(child, "id");
        !id.is_empty()
            && model::is_child_member_of_team(child, &team)
            && !identity_blocked(st, mother, child)
            && gateway::is_team_admin(st, mother_id, &id)
    })
}

/// 母号已确认封禁且没有可接管的未封禁管理员，后续操作不应再尝试登录。
pub(crate) fn team_management_blocked(st: &State, mother_id: &str) -> bool {
    st.mother(mother_id).is_some_and(mother_is_banned) && !team_has_unbanned_admin(st, mother_id)
}

pub(crate) fn recorded_ban_failure(st: &State, mother_id: &str) -> Option<Value> {
    if !team_management_blocked(st, mother_id) {
        return None;
    }
    Some(json!({
        "ok": false,
        "status": 409,
        "code": "account_banned",
        "message": "OpenAI 账号已被停用或封禁",
        "banned": true,
        "terminal": true,
        "skipped": true,
        "source": "recorded_account_ban",
        "motherId": mother_id,
    }))
}

/// 对应原 `teamOwnerCandidateChildren`（732-745）。
/// `mother_id` 是母号本地记录 ID；返回值是子号本地记录 ID。
pub(crate) fn team_owner_candidate_children(st: &State, mother_id: &str) -> Vec<String> {
    let Some(mother) = st.mother(mother_id) else {
        return Vec::new();
    };
    let mut email_sources: Vec<&Value> = vec![at(mother, "email")];
    for owner in arr(mother, "ownerAccounts") {
        email_sources.push(at(owner, "email"));
    }
    let owner_emails: Vec<String> = email_sources
        .into_iter()
        .filter(|value| truthy(value))
        .map(|value| lower(&js_string(value)))
        .collect();
    let linked_ids: Vec<String> = arr(mother, "ownerAccounts")
        .iter()
        .map(|owner| js_string(at(owner, "linkedFreeAccountId")))
        .filter(|value| !value.is_empty())
        .collect();
    let team_id = text(mother, "team");
    st.children
        .iter()
        .filter(|child| {
            if identity_blocked(st, mother, child) {
                return false;
            }
            if !model::is_child_member_of_team(child, &team_id) {
                return false;
            }
            let email = lower_at(child, "email");
            let is_owner = child_is_workspace_owner(child, mother)
                || child_matches_known_team_owner(child, mother)
                || owner_emails.iter().any(|known| known == &email)
                || linked_ids
                    .iter()
                    .any(|known| known == &js_string(at(child, "id")));
            is_owner && has_credential(child)
        })
        .map(|child| s(child, "id").to_owned())
        .collect()
}

/// 对应原 `recoverTeamManagerToken`（747-856）。
/// `mother_id` 是母号本地记录 ID；`options` 支持 `force`、`primaryOnly`、
/// `allowCredentialLogin` 与 `bypassCooldown`。
pub(crate) async fn recover_team_manager_token(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    options: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json!({ "ok": false, "status": 400, "message": "workspace_id_required" });
    };
    let account_id = at(&mother, "accountId").clone();
    if !truthy(&account_id) {
        return json!({ "ok": false, "status": 400, "message": "workspace_id_required" });
    }
    let workspace_id = js_string(&account_id);
    let force = flag(options, "force");
    let primary_only = flag(options, "primaryOnly");
    let bypass_cooldown = flag(options, "bypassCooldown");
    let allow_credential_login = match options.get("allowCredentialLogin") {
        Some(value) => truthy(value),
        None => true,
    };
    if let Some(failure) = recorded_ban_failure(st, mother_id) {
        return failure;
    }
    let mother_email = lower_at(&mother, "email");
    let is_mother_identity =
        |record: &Value| !mother_email.is_empty() && lower_at(record, "email") == mother_email;
    if needs_ban_review(&mother) {
        return review_required();
    }
    if primary_only && identity_blocked(st, &mother, &mother) {
        return json!({"ok":false,"status":409,"code":"account_banned","skipped":true});
    }
    if primary_only
        && !force
        && team_token_details(&js_string(at(&mother, "accessToken")), &workspace_id).is_none()
    {
        let primary_email = {
            let raw = if truthy(at(&mother, "primaryOwnerEmail")) {
                at(&mother, "primaryOwnerEmail")
            } else {
                at(&mother, "email")
            };
            lower(&js_string(raw))
        };
        let team_id = text(&mother, "team");
        let linked_child = st
            .children
            .iter()
            .find(|child| {
                !identity_blocked(st, &mother, child)
                    && lower_at(child, "email") == primary_email
                    && model::is_child_member_of_team(child, &team_id)
            })
            .cloned();
        let child_token = linked_child.and_then(|child| workspace_token_for(&child, &workspace_id));
        let owner = arr(&mother, "ownerAccounts")
            .iter()
            .find(|owner| {
                lower_at(owner, "email") == primary_email && !identity_blocked(st, &mother, owner)
            })
            .filter(|owner| truthy(at(owner, "accessToken")))
            .cloned();
        let mut candidates: Vec<(&str, Value)> = Vec::new();
        if let Some(token) = child_token {
            candidates.push(("linked_primary_child_token", token));
        }
        if let Some(owner) = owner {
            candidates.push(("linked_primary_owner_token", owner));
        }
        if let Some((source, record)) = candidates.into_iter().find(|(_, record)| {
            team_token_details(&js_string(at(record, "accessToken")), &workspace_id).is_some()
        }) {
            let access_token = at(&record, "accessToken").clone();
            let claims = upstream::access_token_claims(&js_string(&access_token));
            let history_email = if truthy(at(&mother, "email")) {
                js_string(at(&mother, "email"))
            } else {
                primary_email
            };
            st.update_mother(mother_id, |target| {
                set(target, "accessToken", access_token.clone());
                set(
                    target,
                    "refreshToken",
                    or_default(at(&record, "refreshToken"), at(target, "refreshToken")),
                );
                set(
                    target,
                    "idToken",
                    or_default(at(&record, "idToken"), at(target, "idToken")),
                );
                set(
                    target,
                    "clientId",
                    or_default(at(&record, "clientId"), at(target, "clientId")),
                );
                let record_user = if truthy(at(&record, "userId")) {
                    at(&record, "userId")
                } else {
                    at(&record, "chatgptUserId")
                };
                set(
                    target,
                    "chatgptUserId",
                    or_default(record_user, at(target, "chatgptUserId")),
                );
                set(
                    target,
                    "expiresAt",
                    first_truthy(&[
                        at(&claims, "expiresAt"),
                        at(&record, "expiresAt"),
                        at(target, "expiresAt"),
                    ]),
                );
                set(
                    target,
                    "token",
                    json!(model::preview(access_token.as_str().unwrap_or(""))),
                );
            });
            st.add_history(
                "恢复 Team 管理凭据",
                &format!("{history_email} 已复用关联账号的新 Team Token"),
                "success",
                &json!({}),
            );
            ctx.checkpoint(st).await;
            return json!({ "ok": true, "status": 200, "source": source });
        }
    }

    if !force {
        let stored_ok = if primary_only {
            let current = st
                .mother(mother_id)
                .cloned()
                .unwrap_or_else(|| mother.clone());
            team_token_details(&js_string(at(&current, "accessToken")), &workspace_id).is_some()
        } else {
            team_manager_context(st, mother_id).is_some()
        };
        if stored_ok {
            return json!({ "ok": true, "status": 200, "source": "stored_team_token" });
        }
    }

    let mut records = vec![RecordRef::Mother];
    if !primary_only {
        records.extend((0..arr(&mother, "ownerAccounts").len()).map(RecordRef::Owner));
    }

    for record_ref in &records {
        let Some(record) = record_snapshot(st, mother_id, *record_ref).filter(|r| {
            st.mother(mother_id)
                .is_some_and(|m| !identity_blocked(st, m, r))
        }) else {
            continue;
        };
        let refresh_token = js_string(at(&record, "refreshToken"));
        if refresh_token.is_empty() || rs::refresh_token_handed_to_rs(st, &refresh_token) {
            continue;
        }
        let client_id = js_string(at(&record, "clientId"));
        let refreshed =
            upstream::refresh_open_ai_access_token(ctx, &refresh_token, &client_id).await;
        if !ok(&refreshed) {
            if is_mother_identity(&record) || matches!(*record_ref, RecordRef::Mother) {
                sync::mark_mother_banned(st, mother_id, "team_refresh_token", &refreshed);
            } else if let Some(child_id) = st
                .children
                .iter()
                .find(|child| {
                    !lower_at(&record, "email").is_empty()
                        && lower_at(child, "email") == lower_at(&record, "email")
                })
                .map(|child| text(child, "id"))
            {
                sync::mark_child_banned(st, &child_id, mother_id, &refreshed);
            }
            if let Some(failure) = recorded_ban_failure(st, mother_id) {
                ctx.checkpoint(st).await;
                return failure;
            }
            continue;
        }
        let claims = if truthy(at(&refreshed, "claims")) {
            at(&refreshed, "claims").clone()
        } else {
            upstream::access_token_claims(&js_string(at(&refreshed, "accessToken")))
        };
        if js_string(at(&claims, "accountId")) != workspace_id {
            continue;
        }
        record_update(st, mother_id, *record_ref, |target| {
            let refresh = first_truthy(&[at(&refreshed, "refreshToken")]);
            if truthy(&refresh) {
                set(target, "refreshToken", refresh);
            }
            let id_token = first_truthy(&[at(&refreshed, "idToken")]);
            if truthy(&id_token) {
                set(target, "idToken", id_token);
            }
            set(target, "accessToken", at(&refreshed, "accessToken").clone());
            let claims_client = at(at(&refreshed, "claims"), "clientId");
            set(
                target,
                "clientId",
                or_default(claims_client, at(target, "clientId")),
            );
            set(
                target,
                "expiresAt",
                first_truthy(&[at(&claims, "expiresAt"), at(target, "expiresAt")]),
            );
        });
        let current = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| mother.clone());
        let record_email = record_snapshot(st, mother_id, *record_ref)
            .map(|record| js_string(at(&record, "email")))
            .unwrap_or_default();
        let shown_email = if record_email.is_empty() {
            js_string(at(&current, "email"))
        } else {
            record_email
        };
        let team = js_string(at(&current, "team"));
        st.add_history(
            "刷新 Team 管理凭据",
            &format!("{shown_email} 已通过 refresh token 恢复 {team}"),
            "success",
            &json!({}),
        );
        ctx.checkpoint(st).await;
        return json!({ "ok": true, "status": 200, "source": "team_refresh_token" });
    }

    if !allow_credential_login {
        return json!({
            "ok": false,
            "status": 401,
            "message": "workspace_owner_token_required",
            "code": "stored_token_unavailable",
        });
    }

    let last_attempt = st
        .mother(mother_id)
        .map(|mother| at(mother, "lastManagerRecoveryAttemptAt").clone())
        .unwrap_or(Value::Null);
    let retry_after = if bypass_cooldown {
        0
    } else {
        policy::manager_login_cooldown(&last_attempt, MANAGER_RECOVERY_COOLDOWN_MS, now_ms())
    };
    if retry_after > 0 {
        return json!({
            "ok": false,
            "status": 429,
            "code": "workspace_manager_recovery_cooldown",
            "message": "workspace_manager_recovery_cooldown",
            "retryAfterMs": retry_after,
        });
    }
    st.update_mother(mother_id, |mother| {
        set(mother, "lastManagerRecoveryAttemptAt", json!(now_iso()));
    });
    ctx.checkpoint(st).await;

    let mut last_failure: Option<Value> = None;
    let mut last_failure_email = String::new();
    let mut failures: Vec<Value> = Vec::new();

    if !primary_only {
        for child_id in team_owner_candidate_children(st, mother_id) {
            let exchanged = auth::switch_workspace_with_free_recovery(
                ctx,
                st,
                &child_id,
                &workspace_id,
                &Value::Null,
            )
            .await;
            if ok(&exchanged) {
                let child_email = st
                    .child(&child_id)
                    .map(|child| js_string(at(child, "email")))
                    .unwrap_or_default();
                let current = st
                    .mother(mother_id)
                    .cloned()
                    .unwrap_or_else(|| mother.clone());
                let team = js_string(at(&current, "team"));
                st.add_history(
                    "恢复 Team 管理凭据",
                    &format!("{child_email} 已重新取得 {team} 的管理 Token"),
                    "success",
                    &json!({}),
                );
                ctx.checkpoint(st).await;
                let source = text(at(&exchanged, "freeAuth"), "source");
                let source = if source.is_empty() {
                    "workspace_exchange".to_owned()
                } else {
                    source
                };
                return json!({
                    "ok": true,
                    "status": 200,
                    "source": source,
                    "childId": child_id,
                });
            }
            let child_email = st
                .child(&child_id)
                .map(|child| js_string(at(child, "email")))
                .unwrap_or_default();
            last_failure_email = child_email.clone();
            failures.push(failure_entry(
                &child_email,
                "workspace_exchange",
                &exchanged,
            ));
            last_failure = Some(exchanged);
        }
    }

    for record_ref in &records {
        let Some(record) = record_snapshot(st, mother_id, *record_ref).filter(|r| {
            st.mother(mother_id)
                .is_some_and(|m| !identity_blocked(st, m, r))
        }) else {
            continue;
        };
        let email = js_string(at(&record, "email"));
        let password = js_string(at(&record, "password"));
        let has_totp = truthy(at(&record, "totp")) || truthy(at(&record, "secret"));
        if email.is_empty() || password.is_empty() || !has_totp {
            continue;
        }
        if sync::child_is_banned(&record) {
            let ban_reason = s(&record, "banReason");
            let banned = json!({
                "ok": false,
                "status": 409,
                "code": "account_banned",
                "message": if ban_reason.is_empty() {
                    "账号已封禁，不能生成 Team JSON"
                } else {
                    ban_reason
                },
                "banned": true,
            });
            last_failure_email = email.clone();
            failures.push(failure_entry(&email, "credential_login", &banned));
            last_failure = Some(banned);
            continue;
        }
        let mut temporary = record.clone();
        set(&mut temporary, "workspaceTokens", json!({}));
        set(&mut temporary, "workspaceHistory", json!([]));
        let sessions = at(&record, "teamAuthSessions");
        set(
            &mut temporary,
            "teamAuthSessions",
            if sessions.is_object() {
                sessions.clone()
            } else {
                json!({})
            },
        );
        let login_options = json!({ "workspaceId": workspace_id.trim() });
        let authenticated = auth::protocol_login(ctx, &temporary, &login_options).await;
        if !ok(&authenticated) {
            if matches!(*record_ref, RecordRef::Mother) || is_mother_identity(&record) {
                sync::mark_mother_banned(st, mother_id, "team_credential_login", &authenticated);
            } else if let Some(child_id) = st
                .children
                .iter()
                .find(|child| {
                    !lower_at(&record, "email").is_empty()
                        && lower_at(child, "email") == lower_at(&record, "email")
                })
                .map(|child| text(child, "id"))
            {
                sync::mark_child_banned(st, &child_id, mother_id, &authenticated);
            }
            if let Some(failure) = recorded_ban_failure(st, mother_id) {
                ctx.checkpoint(st).await;
                return failure;
            }
            last_failure_email = email.clone();
            failures.push(failure_entry(&email, "credential_login", &authenticated));
            last_failure = Some(authenticated);
            ctx.checkpoint(st).await;
            continue;
        }
        let login_access = js_string(at(&authenticated, "accessToken"));
        let claims = upstream::access_token_claims(&login_access);
        if js_string(at(&claims, "accountId")) != workspace_id {
            let mismatch = json!({
                "ok": false,
                "status": 502,
                "code": "team_workspace_mismatch",
                "message": "OAuth 登录后未选择目标 Team 空间",
            });
            last_failure_email = email.clone();
            failures.push(failure_entry(&email, "credential_login", &mismatch));
            last_failure = Some(mismatch);
            ctx.checkpoint(st).await;
            continue;
        }
        let oauth = json!({
            "refreshToken": at(&authenticated, "refreshToken").clone(),
            "idToken": at(&authenticated, "idToken").clone(),
            "clientId": if truthy(at(&authenticated, "clientId")) {
                at(&authenticated, "clientId").clone()
            } else {
                at(&record, "clientId").clone()
            },
            "source": "team_email_password_2fa",
        });
        let mut saved = temporary.clone();
        let Some(token) =
            save_workspace_token(&mut saved, &workspace_id, &login_access, &claims, &oauth)
        else {
            continue;
        };
        if !truthy(at(&token, "accessToken")) {
            continue;
        }
        record_update(st, mother_id, *record_ref, |target| {
            set(target, "accessToken", at(&token, "accessToken").clone());
            set(
                target,
                "refreshToken",
                or_default(at(&token, "refreshToken"), at(target, "refreshToken")),
            );
            set(
                target,
                "idToken",
                or_default(at(&token, "idToken"), at(target, "idToken")),
            );
            set(
                target,
                "clientId",
                or_default(at(&token, "clientId"), at(target, "clientId")),
            );
            set(
                target,
                "chatgptUserId",
                or_default(at(&token, "userId"), at(target, "chatgptUserId")),
            );
            set(
                target,
                "expiresAt",
                first_truthy(&[at(&token, "expiresAt"), at(target, "expiresAt")]),
            );
            set(target, "teamAuthSessions", json!({}));
        });
        let current = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| mother.clone());
        let team = js_string(at(&current, "team"));
        st.add_history(
            "重新登录 Team 所有者",
            &format!("{email} 已通过邮箱、密码和 2FA 恢复 {team}"),
            "success",
            &json!({}),
        );
        ctx.checkpoint(st).await;
        return json!({ "ok": true, "status": 200, "source": "team_email_password_2fa" });
    }

    let final_status = last_failure.as_ref().map_or(401, |failure| {
        let value = status(failure);
        if value == 0 { 401 } else { value }
    });
    let final_message = last_failure
        .as_ref()
        .map(|failure| text(failure, "message"))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "workspace_owner_token_required".to_owned());
    let final_code = last_failure.as_ref().map(code_value).unwrap_or(Value::Null);
    let final_email = if last_failure_email.is_empty() {
        Value::Null
    } else {
        json!(last_failure_email)
    };
    let failures = failures.into_iter().take(8).collect::<Vec<_>>();
    json!({
        "ok": false,
        "status": final_status,
        "message": final_message,
        "code": final_code,
        "email": final_email,
        "failures": failures,
    })
}

/// 对应原 `saveWorkspaceToken`（857-875）。
/// `workspace_id` 是上游工作区 ID（`accountId`），写入 `workspaceTokens[workspace_id]`；
/// `claims.accountId` 必须与之相同。
pub(crate) fn save_workspace_token(
    child: &mut Value,
    workspace_id: &str,
    access_token: &str,
    claims: &Value,
    oauth: &Value,
) -> Option<Value> {
    if !child.is_object() || workspace_id.is_empty() || access_token.is_empty() {
        return None;
    }
    if s(claims, "accountId") != workspace_id {
        return None;
    }
    let previous = {
        let stored = at(at(child, "workspaceTokens"), workspace_id);
        if stored.is_object() {
            stored.clone()
        } else {
            json!({})
        }
    };
    let account_id = if truthy(at(claims, "accountId")) {
        at(claims, "accountId").clone()
    } else {
        json!(workspace_id)
    };
    let user_id = if truthy(at(claims, "userId")) {
        at(claims, "userId").clone()
    } else if truthy(at(child, "chatgptUserId")) {
        at(child, "chatgptUserId").clone()
    } else {
        Value::Null
    };
    let expires_at = if truthy(at(claims, "expiresAt")) {
        at(claims, "expiresAt").clone()
    } else {
        Value::Null
    };
    let refresh_token = nullish(at(oauth, "refreshToken"), at(&previous, "refreshToken"));
    let refresh_token = if refresh_token.is_null() {
        json!("")
    } else {
        refresh_token
    };
    let id_token = nullish(at(oauth, "idToken"), at(&previous, "idToken"));
    let id_token = if id_token.is_null() {
        json!("")
    } else {
        id_token
    };
    let client_id = if !at(oauth, "clientId").is_null() {
        at(oauth, "clientId").clone()
    } else if !at(&previous, "clientId").is_null() {
        at(&previous, "clientId").clone()
    } else if !at(child, "clientId").is_null() {
        at(child, "clientId").clone()
    } else {
        json!("")
    };
    let sub2api = nullish(at(oauth, "sub2api"), at(&previous, "sub2api"));
    let source = if truthy(at(oauth, "source")) {
        at(oauth, "source").clone()
    } else {
        json!("workspace_session_exchange")
    };
    let mut record = previous;
    set(&mut record, "accessToken", json!(access_token));
    set(&mut record, "accountId", account_id);
    set(&mut record, "userId", user_id);
    set(&mut record, "expiresAt", expires_at);
    set(&mut record, "refreshToken", refresh_token);
    set(&mut record, "idToken", id_token);
    set(&mut record, "clientId", client_id);
    set(&mut record, "sub2api", sub2api);
    set(&mut record, "acquiredAt", json!(now_iso()));
    set(&mut record, "source", source);
    object_at(child, "workspaceTokens").insert(workspace_id.to_owned(), record.clone());
    Some(record)
}

/// 对应原 `accessTokenFromSessionPayload`（3414-3430）
pub(crate) fn access_token_from_session_payload(payload: &Value) -> String {
    let session = at(payload, "session");
    let data = at(payload, "data");
    let candidates = [
        payload,
        session,
        data,
        at(data, "session"),
        at(payload, "user"),
    ];
    for candidate in candidates {
        if candidate.is_null() {
            continue;
        }
        for key in ["access_token", "accessToken", "token"] {
            let raw = at(candidate, key);
            if truthy(raw) {
                let token = text_of(raw);
                if !token.is_empty() {
                    return token;
                }
            }
        }
    }
    String::new()
}

/// 对应原 `childIsWorkspaceOwner`（3432-3441）
pub(crate) fn child_is_workspace_owner(child: &Value, mother: &Value) -> bool {
    let team_id = text(mother, "team");
    if let Some(membership) = model::membership_for(child, &team_id) {
        if truthy(at(membership, "role")) {
            let member = json!({
                "email": at(child, "email").clone(),
                "role": at(membership, "role").clone(),
            });
            return upstream::member_is_owner(&member, mother);
        }
        if truthy(at(membership, "ownerRoleStatus")) {
            return s(membership, "ownerRoleStatus") == "applied";
        }
    }
    let email = lower_at(child, "email");
    if let Some(member) = arr(mother, "members")
        .iter()
        .find(|member| lower_at(member, "email") == email)
    {
        return upstream::member_is_owner(member, mother);
    }
    child.get("team") == mother.get("team")
        && (s(child, "ownerRoleStatus") == "applied"
            || upstream::member_is_owner(at(child, "memberSnapshot"), mother))
}

/// 对应原 `childMatchesKnownTeamOwner`（3443-3451）
pub(crate) fn child_matches_known_team_owner(child: &Value, mother: &Value) -> bool {
    let email = lower_at(child, "email");
    if email.is_empty() || !truthy(mother) {
        return false;
    }
    let team_id = text(mother, "team");
    if let Some(membership) = model::membership_for(child, &team_id) {
        if truthy(at(membership, "role")) {
            let member = json!({
                "email": at(child, "email").clone(),
                "role": at(membership, "role").clone(),
            });
            if !upstream::member_is_owner(&member, mother) {
                return false;
            }
        }
        if s(membership, "ownerRoleStatus") == "skipped" {
            return false;
        }
    }
    if lower_at(mother, "email") == email {
        return true;
    }
    arr(mother, "ownerAccounts")
        .iter()
        .any(|owner| lower_at(owner, "email") == email)
}

/// 对应原 `upsertTeamOwnerFromChild`（3453-3498）；`workspace_id` 是上游工作区 ID。
pub(crate) fn upsert_team_owner_from_child(
    mother: &mut Value,
    child: &Value,
    workspace_id: &str,
    workspace_token: &Value,
) -> Option<Value> {
    if !mother.is_object()
        || child.is_null()
        || !truthy(at(child, "email"))
        || !truthy(at(workspace_token, "accessToken"))
    {
        return None;
    }
    if !at(mother, "ownerAccounts").is_array() {
        set(mother, "ownerAccounts", json!([]));
    }
    let target = js_string(at(child, "email")).to_lowercase();
    let index = arr(mother, "ownerAccounts")
        .iter()
        .position(|owner| js_string(at(owner, "email")).to_lowercase() == target);
    let previous = index
        .and_then(|index| arr(mother, "ownerAccounts").get(index))
        .filter(|owner| owner.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let team_id = text(mother, "team");
    let membership = model::membership_for(child, &team_id).cloned();
    let name = {
        let chosen = first_truthy(&[at(child, "name"), at(&previous, "name")]);
        if chosen.is_null() {
            at(child, "email").clone()
        } else {
            chosen
        }
    };
    let password = or_default(at(child, "password"), at(&previous, "password"));
    let totp = {
        let chosen = first_truthy(&[
            at(child, "totp"),
            at(child, "secret"),
            at(&previous, "totp"),
        ]);
        if chosen.is_null() { json!("") } else { chosen }
    };
    let mailbox_url = or_default(at(child, "mailboxUrl"), at(&previous, "mailboxUrl"));
    let refresh_token = or_default(
        at(workspace_token, "refreshToken"),
        at(&previous, "refreshToken"),
    );
    let id_token = or_default(at(workspace_token, "idToken"), at(&previous, "idToken"));
    let client_id = {
        let chosen = first_truthy(&[
            at(workspace_token, "clientId"),
            at(child, "clientId"),
            at(&previous, "clientId"),
        ]);
        if chosen.is_null() { json!("") } else { chosen }
    };
    let chatgpt_user_id = {
        let chosen = first_truthy(&[
            at(workspace_token, "userId"),
            at(child, "chatgptUserId"),
            at(&previous, "chatgptUserId"),
        ]);
        if chosen.is_null() { json!("") } else { chosen }
    };
    let team = if truthy(at(mother, "team")) {
        at(mother, "team").clone()
    } else {
        json!(workspace_id)
    };
    let expires_at = first_truthy(&[at(workspace_token, "expiresAt"), at(&previous, "expiresAt")]);
    let quota5h = nullish_opt(
        membership
            .as_ref()
            .map(|membership| at(membership, "quota5h")),
        at(&previous, "quota5h"),
    );
    let quota7d = nullish_opt(
        membership
            .as_ref()
            .map(|membership| at(membership, "quota7d")),
        at(&previous, "quota7d"),
    );
    let membership_snapshot = membership
        .as_ref()
        .map(|membership| at(membership, "quotaSnapshot").clone())
        .unwrap_or(Value::Null);
    let quota_snapshot = first_truthy(&[&membership_snapshot, at(&previous, "quotaSnapshot")]);
    let membership_quota_updated = membership
        .as_ref()
        .map(|membership| at(membership, "quotaUpdatedAt").clone())
        .unwrap_or(Value::Null);
    let quota_updated_at =
        first_truthy(&[&membership_quota_updated, at(&previous, "quotaUpdatedAt")]);
    let workspace_token_updated_at = if truthy(at(workspace_token, "acquiredAt")) {
        at(workspace_token, "acquiredAt").clone()
    } else {
        json!(now_iso())
    };
    let mut next = previous;
    set(&mut next, "email", at(child, "email").clone());
    set(&mut next, "name", name);
    set(&mut next, "password", password);
    set(&mut next, "totp", totp);
    set(&mut next, "mailboxUrl", mailbox_url);
    set(
        &mut next,
        "accessToken",
        at(workspace_token, "accessToken").clone(),
    );
    set(&mut next, "refreshToken", refresh_token);
    set(&mut next, "idToken", id_token);
    set(&mut next, "clientId", client_id);
    set(&mut next, "chatgptUserId", chatgpt_user_id);
    set(&mut next, "accountId", json!(workspace_id));
    set(&mut next, "team", team);
    set(&mut next, "plan", json!("team"));
    set(&mut next, "planType", json!("team"));
    set(&mut next, "tokenScope", json!("team"));
    set(&mut next, "expiresAt", expires_at);
    set(&mut next, "quota5h", quota5h);
    set(&mut next, "quota7d", quota7d);
    set(&mut next, "quotaSnapshot", quota_snapshot);
    set(&mut next, "quotaUpdatedAt", quota_updated_at);
    set(&mut next, "linkedFreeAccountId", at(child, "id").clone());
    set(
        &mut next,
        "workspaceTokenUpdatedAt",
        workspace_token_updated_at,
    );
    match index {
        Some(index) => {
            if let Some(slot) = mother
                .get_mut("ownerAccounts")
                .and_then(Value::as_array_mut)
                .and_then(|items| items.get_mut(index))
            {
                *slot = next.clone();
            }
        }
        None => {
            if let Some(items) = mother
                .get_mut("ownerAccounts")
                .and_then(Value::as_array_mut)
            {
                items.push(next.clone());
            }
        }
    }
    let primary_raw = if truthy(at(mother, "primaryOwnerEmail")) {
        at(mother, "primaryOwnerEmail")
    } else {
        at(mother, "email")
    };
    let primary_email = lower(&js_string(primary_raw));
    if target == primary_email {
        set(
            mother,
            "accessToken",
            at(workspace_token, "accessToken").clone(),
        );
        set(
            mother,
            "refreshToken",
            or_default(
                at(workspace_token, "refreshToken"),
                at(mother, "refreshToken"),
            ),
        );
        set(
            mother,
            "idToken",
            or_default(at(workspace_token, "idToken"), at(mother, "idToken")),
        );
        let client_id = {
            let chosen = first_truthy(&[
                at(workspace_token, "clientId"),
                at(child, "clientId"),
                at(mother, "clientId"),
            ]);
            if chosen.is_null() { json!("") } else { chosen }
        };
        set(mother, "clientId", client_id);
        let chatgpt_user_id = {
            let chosen = first_truthy(&[
                at(workspace_token, "userId"),
                at(child, "chatgptUserId"),
                at(mother, "chatgptUserId"),
            ]);
            if chosen.is_null() { json!("") } else { chosen }
        };
        set(mother, "chatgptUserId", chatgpt_user_id);
        set(
            mother,
            "expiresAt",
            first_truthy(&[at(workspace_token, "expiresAt"), at(mother, "expiresAt")]),
        );
        set(
            mother,
            "token",
            json!(model::preview(
                at(workspace_token, "accessToken").as_str().unwrap_or("")
            )),
        );
    }
    Some(next)
}

/// 对应原 `removeTeamOwnerForChild`（3500-3509）
pub(crate) fn remove_team_owner_for_child(mother: &mut Value, child: &Value) {
    if !mother.is_object() || child.is_null() || !truthy(at(child, "email")) {
        return;
    }
    if !mother.get("ownerAccounts").is_some_and(Value::is_array) {
        return;
    }
    let email = js_string(at(child, "email")).to_lowercase();
    let primary_owner = js_string(at(mother, "email")).to_lowercase();
    if let Some(items) = mother
        .get_mut("ownerAccounts")
        .and_then(Value::as_array_mut)
    {
        items.retain(|owner| {
            let owner_email = js_string(at(owner, "email")).to_lowercase();
            owner_email != email || owner_email == primary_owner
        });
    }
}

#[derive(Clone, Copy)]
enum RecordRef {
    Mother,
    Owner(usize),
}

fn record_snapshot(st: &State, mother_id: &str, record: RecordRef) -> Option<Value> {
    let mother = st.mother(mother_id)?;
    match record {
        RecordRef::Mother => Some(mother.clone()),
        RecordRef::Owner(index) => arr(mother, "ownerAccounts").get(index).cloned(),
    }
}

fn record_update(
    st: &mut State,
    mother_id: &str,
    record: RecordRef,
    change: impl FnOnce(&mut Value),
) {
    match record {
        RecordRef::Mother => {
            st.update_mother(mother_id, change);
        }
        RecordRef::Owner(index) => {
            st.update_mother(mother_id, |mother| {
                if let Some(slot) = mother
                    .get_mut("ownerAccounts")
                    .and_then(Value::as_array_mut)
                    .and_then(|items| items.get_mut(index))
                {
                    change(slot);
                }
            });
        }
    }
}

fn has_credential(record: &Value) -> bool {
    truthy(at(record, "accessToken"))
        || truthy(at(record, "refreshToken"))
        || (truthy(at(record, "email")) && truthy(at(record, "password")))
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) if number.as_f64().is_some_and(|number| number != 0.0) => {
            number.to_string()
        }
        Value::Bool(true) => "true".to_owned(),
        _ => String::new(),
    }
}

fn first_truthy(values: &[&Value]) -> Value {
    for value in values {
        if truthy(value) {
            return (*value).clone();
        }
    }
    Value::Null
}

fn or_default(primary: &Value, fallback: &Value) -> Value {
    if truthy(primary) {
        primary.clone()
    } else if truthy(fallback) {
        fallback.clone()
    } else {
        json!("")
    }
}

fn nullish(primary: &Value, fallback: &Value) -> Value {
    if !primary.is_null() {
        primary.clone()
    } else {
        fallback.clone()
    }
}

fn nullish_opt(primary: Option<&Value>, fallback: &Value) -> Value {
    match primary {
        Some(value) if !value.is_null() => value.clone(),
        _ if !fallback.is_null() => fallback.clone(),
        _ => Value::Null,
    }
}

fn code_value(result: &Value) -> Value {
    let code = at(result, "code");
    if truthy(code) {
        code.clone()
    } else {
        Value::Null
    }
}

fn failure_entry(email: &str, source: &str, result: &Value) -> Value {
    let status = match int(result, "status") {
        Some(value) if value != 0 => json!(value),
        _ => Value::Null,
    };
    let message: String = js_string(at(result, "message")).chars().take(200).collect();
    json!({
        "email": email,
        "source": source,
        "status": status,
        "code": code_value(result),
        "message": message,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::json;

    use super::*;

    fn token(account_id: &str, expires_in_secs: i64) -> String {
        let header = URL_SAFE_NO_PAD.encode("{}");
        let exp = crate::json::now_ms() / 1000 + expires_in_secs;
        let payload = URL_SAFE_NO_PAD.encode(
            json!({ "exp": exp, "auth": { "chatgpt_account_id": account_id } }).to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    fn owner(email: &str, access_token: String) -> Value {
        json!({
            "email": email,
            "accessToken": access_token,
            "accountId": "ws-a",
        })
    }

    #[test]
    fn banned_mother_and_owner_copy_are_excluded() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "accessToken": token("ws-a", 3600),
            "banStatus": "banned",
            "ownerAccounts": [
                owner("mother@example.com", token("ws-a", 7200)),
                owner("admin@example.com", token("ws-a", 1800)),
            ],
        });
        let st = State::for_test(json!({}), vec![mother], vec![]);
        let contexts = team_manager_contexts(&st, "m1", "");
        assert_eq!(contexts.len(), 1);
        assert_eq!(s(&contexts[0], "managerEmail"), "admin@example.com");
    }

    #[test]
    fn unbanned_mother_keeps_expiry_order() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "accessToken": token("ws-a", 3600),
            "ownerAccounts": [owner("admin@example.com", token("ws-a", 1800))],
        });
        let st = State::for_test(json!({}), vec![mother], vec![]);
        let contexts = team_manager_contexts(&st, "m1", "");
        assert_eq!(contexts.len(), 2);
        assert_eq!(s(&contexts[0], "managerSource"), "team_primary");
        assert_eq!(s(&contexts[1], "managerEmail"), "admin@example.com");
    }

    #[test]
    fn banned_child_owner_account_is_excluded() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "accessToken": token("ws-a", 3600),
            "ownerAccounts": [
                owner("banned-admin@example.com", token("ws-a", 7200)),
                owner("admin@example.com", token("ws-a", 1800)),
            ],
        });
        let children = vec![json!({
            "id": "c1",
            "email": "banned-admin@example.com",
            "status": "banned",
            "banStatus": "banned",
        })];
        let st = State::for_test(json!({}), vec![mother], children);
        let contexts = team_manager_contexts(&st, "m1", "");
        assert_eq!(contexts.len(), 2);
        assert_eq!(s(&contexts[0], "managerSource"), "team_primary");
        assert_eq!(s(&contexts[1], "managerEmail"), "admin@example.com");
    }

    #[test]
    fn manager_retryable_switches_only_on_auth_rate_limit_server_or_readonly_no_response() {
        for status_code in [401, 403, 429, 500, 502, 599] {
            let result = json!({ "ok": false, "status": status_code });
            assert!(manager_retryable(&result, false));
            assert!(manager_retryable(&result, true));
        }
        for status_code in [400, 404, 408, 409, 422] {
            let result = json!({ "ok": false, "status": status_code });
            assert!(!manager_retryable(&result, false));
            assert!(!manager_retryable(&result, true));
        }
        let no_response = json!({ "ok": false, "status": 0, "message": "request timed out" });
        assert!(manager_retryable(&no_response, true));
        assert!(!manager_retryable(&no_response, false));
        let missing_status = json!({ "ok": false, "message": "transport error" });
        assert!(manager_retryable(&missing_status, true));
        assert!(!manager_retryable(&missing_status, false));
        let remapped_transport = json!({
            "ok": false,
            "status": 502,
            "upstreamStatus": 0,
            "message": "timed out",
        });
        assert!(manager_retryable(&remapped_transport, true));
        assert!(!manager_retryable(&remapped_transport, false));
        assert!(!manager_retryable(
            &json!({ "ok": true, "status": 200 }),
            true
        ));
        assert!(!manager_retryable(
            &json!({ "ok": true, "status": 0 }),
            true
        ));
    }

    #[test]
    fn recorded_management_ban_blocks_until_unbanned_admin_exists() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "accessToken": "stored",
            "banStatus": "banned",
            "recoveryBlocked": "account_banned",
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        assert!(team_management_blocked(&st, "m1"));
        let failure = recorded_ban_failure(&st, "m1").unwrap();
        assert_eq!(failure["status"], 409);
        assert_eq!(failure["code"], "account_banned");
        assert_eq!(failure["banned"], true);
        assert_eq!(failure["skipped"], true);
        st.children.push(json!({
            "id": "admin",
            "email": "admin@example.com",
            "status": "active",
            "workspaceHistory": [{
                "team": "team-a",
                "status": "active",
                "role": "account-owner",
            }],
        }));
        assert!(team_has_unbanned_admin(&st, "m1"));
        assert!(!team_management_blocked(&st, "m1"));
        assert!(recorded_ban_failure(&st, "m1").is_none());
    }
}
