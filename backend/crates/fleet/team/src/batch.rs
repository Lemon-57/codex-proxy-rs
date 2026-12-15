//! 旧 Free 池账号的一次性入网关迁移，与批量补取母号 Team 管理凭据
//!
//! 对应原 `server/index.mjs` 第 5047-5448 行：
//! - `freeAuthBatchResult`（5047-5060）→ `free_auth_batch_result`
//! - `acquireMissingFreeJson`（5086-5147）→ `migrate_legacy_pool`（登录后写入网关 Free 池分组）
//! - `teamAcquireSkipReason`（5243-5254）→ `team_acquire_skip_reason`
//! - `acquireMissingTeamJson`（5256-5338）→ `acquire_missing_team_json`
//!
//! Free 池账号的凭据由网关保存和刷新，定时维护不再预热本地 Free 凭据（原 `prepareFreeJsonPool`）。
//! 迁移时按设置里的并发数同时登录几个账号（原实现的 `mapWithConcurrency`），取 Team 凭据仍然逐个进行。

use futures::{
    FutureExt,
    stream::{FuturesUnordered, StreamExt},
};
use serde_json::{Value, json as json_macro};

use crate::{
    Job, accounts, auth,
    core::{Ctx, State},
    gateway, json, managers, model, policy,
};

struct FreeAuthBatch {
    results: Vec<Value>,
    acquired: u64,
    failed: u64,
    cancelled: bool,
    width: usize,
}

/// 同时登录的账号数：取设置里的并发数，范围 1 到 10
fn free_auth_width(st: &State) -> usize {
    usize::try_from(model::normalize_concurrency(
        json::at(&st.settings, "concurrency"),
        3,
    ))
    .unwrap_or(1)
    .max(1)
}

/// 给一批账号取 Free 凭据（强制刷新，必要时用账号密码登录）。协议登录不读写本地状态，所以同时进行 `width` 个；
/// 登录前的检查和登录后的写回都要改本地状态，仍然一个一个做。
/// 取消后不再开始新的账号，已经在登录的等它们结束。结果按 `candidates` 的顺序返回
async fn run_free_auth_batch(
    ctx: &Ctx,
    st: &mut State,
    job: &Job,
    candidates: &[String],
    total: u64,
    label: &str,
) -> FreeAuthBatch {
    let width = free_auth_width(st);
    let options = json_macro!({ "refresh": true, "allowCredentialLogin": true });
    let mut slots: Vec<Option<Value>> = candidates.iter().map(|_| None).collect();
    let mut in_flight = FuturesUnordered::new();
    let mut next = 0_usize;
    let mut done = 0_u64;
    let mut acquired = 0_u64;
    let mut failed = 0_u64;
    let mut cancelled = false;
    let mut tally = |index: usize, snapshot: &Value, outcome: &Value| {
        let result = free_auth_batch_result(snapshot, outcome, &Value::Null);
        if json::ok(&result) {
            acquired = acquired.saturating_add(1);
        } else {
            failed = failed.saturating_add(1);
        }
        if let Some(slot) = slots.get_mut(index) {
            *slot = Some(result);
        }
        done = done.saturating_add(1);
        job.progress(
            done,
            total,
            &format!("{label} {done}/{total}，成功 {acquired}，失败 {failed}"),
        );
    };
    loop {
        let can_start = !cancelled && next < candidates.len() && in_flight.len() < width;
        let completed: Option<(usize, String, Value, String, Value)> = if can_start {
            // 还能开始新的账号：只收已经结束的登录，不等待
            in_flight.next().now_or_never().flatten()
        } else {
            in_flight.next().await
        };
        if let Some((index, child_id, snapshot, email, login)) = completed {
            let outcome = auth::finish_child_login(ctx, st, &child_id, &email, &login).await;
            tally(index, &snapshot, &outcome);
            continue;
        }
        if !can_start {
            break;
        }
        if job.cancelled() {
            cancelled = true;
            continue;
        }
        let Some(child_id) = candidates.get(next) else {
            break;
        };
        let index = next;
        next = next.saturating_add(1);
        let snapshot = st.child(child_id).cloned().unwrap_or(Value::Null);
        match auth::begin_child_auth(ctx, st, child_id, &options).await {
            auth::FreeAuthStep::Done(outcome) => tally(index, &snapshot, &outcome),
            auth::FreeAuthStep::Login { account, email } => {
                let child_id = child_id.clone();
                in_flight.push(async move {
                    let login = auth::protocol_login(ctx, &account, &Value::Null).await;
                    (index, child_id, snapshot, email, login)
                });
            }
        }
    }
    FreeAuthBatch {
        results: slots.into_iter().flatten().collect(),
        acquired,
        failed,
        cancelled,
        width,
    }
}

/// 原 `freeAuthBatchResult`：把一次取凭据结果整理成批量条目的统一形状
fn free_auth_batch_result(child: &Value, acquired: &Value, extra: &Value) -> Value {
    let login_message = json::at(json::at(json::at(acquired, "child"), "login"), "message");
    let direct_message = json::at(acquired, "message");
    let message = if json::truthy(direct_message) {
        direct_message.clone()
    } else if json::truthy(login_message) {
        login_message.clone()
    } else {
        Value::Null
    };
    let mut result = json_macro!({
        "id": json::at(child, "id").clone(),
        "email": json::at(child, "email").clone(),
        "ok": json::at(acquired, "ok").as_bool() == Some(true),
        "status": value_or_null(json::at(acquired, "status")),
        "code": value_or_null(json::at(acquired, "code")),
        "message": message,
        "source": value_or_null(json::at(acquired, "source")),
        "needsInput": json::flag(acquired, "needsInput"),
        "browserRequired": json::flag(acquired, "browserRequired"),
    });
    if let Some(extra) = extra.as_object() {
        let object = json::object_of(&mut result);
        for (key, value) in extra {
            object.insert(key.clone(), value.clone());
        }
    }
    result
}

/// 「旧 Free 池账号入网关」：并入网关之前只存在本地 Free 池、还没有网关账号的记录
/// （未封禁、不在任何 Team），按设置的并发数登录取 Free 凭据，再逐个写入网关 Free 池分组，
/// 备注写入登录资料。这是一次性迁移；之后 Free 池只认网关分组
pub(crate) async fn migrate_legacy_pool(ctx: &Ctx, st: &mut State, job: &Job) -> Value {
    let groups = match gateway::resolve_groups(ctx, st, false).await {
        Ok(groups) => groups,
        Err(error) => return error,
    };
    let identities = policy::team_management_identities(&st.mothers);
    let mut candidates: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for child in &st.children {
        if !gateway::legacy_pool_account(child) || is_team_management_account(child, &identities) {
            continue;
        }
        let child_id = json::text(child, "id");
        if child_id.is_empty() {
            continue;
        }
        if auth::free_auth_requires_manual_input(child)
            || auth::free_auth_retry_backoff_active(child)
        {
            let acquired = json_macro!({
                "ok": false,
                "status": 202,
                "code": "manual_or_backoff",
                "message": "账号需要人工完成登录验证，或仍在登录失败后的等待期",
            });
            skipped.push(free_auth_batch_result(
                child,
                &acquired,
                &json_macro!({ "skipped": true }),
            ));
            continue;
        }
        candidates.push(child_id);
    }
    let total = u64::try_from(candidates.len()).unwrap_or(u64::MAX);
    job.progress(
        0,
        total,
        if candidates.is_empty() {
            "没有需要迁移的旧 Free 池账号"
        } else {
            "正在登录旧 Free 池账号"
        },
    );
    let batch = run_free_auth_batch(ctx, st, job, &candidates, total, "已登录").await;
    let mut cancelled = batch.cancelled;
    let mut imported = 0_u64;
    let mut import_failed = 0_u64;
    let mut results = Vec::new();
    for (index, login) in batch.results.into_iter().enumerate() {
        if !json::ok(&login) {
            results.push(login);
            continue;
        }
        if job.cancelled() {
            cancelled = true;
            results.push(login);
            continue;
        }
        let child_id = json::text(&login, "id");
        job.progress(
            u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1),
            total,
            &format!("正在写入网关 Free 池 {}/{}", index.saturating_add(1), total),
        );
        let written = gateway::import_legacy_pool_account(ctx, st, &child_id, &groups.pool).await;
        let mut row = login;
        if json::ok(&written) {
            imported = imported.saturating_add(1);
            json::set(&mut row, "gateway", json_macro!("imported"));
        } else {
            import_failed = import_failed.saturating_add(1);
            json::set(&mut row, "ok", json_macro!(false));
            json::set(&mut row, "code", value_or_null(json::at(&written, "code")));
            json::set(
                &mut row,
                "message",
                value_or_null(json::at(&written, "message")),
            );
        }
        results.push(row);
        ctx.checkpoint(st).await;
    }
    let skipped_count = u64::try_from(skipped.len()).unwrap_or(u64::MAX);
    let partial = batch.failed > 0 || import_failed > 0 || skipped_count > 0 || cancelled;
    let cancel_note = if cancelled { "已取消，" } else { "" };
    let message = format!(
        "{cancel_note}旧 Free 池账号 {} 个，同时登录 {} 个；登录成功 {}、失败 {}，写入网关 {}、写入失败 {}，跳过 {}",
        candidates.len(),
        batch.width,
        batch.acquired,
        batch.failed,
        imported,
        import_failed,
        skipped_count,
    );
    st.add_history(
        "旧 Free 池账号入网关",
        &message,
        if partial { "partial" } else { "success" },
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    results.extend(skipped);
    json_macro!({
        "ok": !partial,
        "status": if partial { 207 } else { 200 },
        "message": message,
        "poolGroup": groups.pool.name,
        "attempted": candidates.len(),
        "loggedIn": batch.acquired,
        "loginFailed": batch.failed,
        "imported": imported,
        "importFailed": import_failed,
        "skipped": skipped_count,
        "cancelled": cancelled,
        "results": results,
    })
}

/// 原 `teamAcquireSkipReason`：空字符串表示可以尝试取 Team 凭据
fn team_acquire_skip_reason(mother: &Value) -> String {
    if !json::truthy(mother) {
        return "mother_not_found".to_owned();
    }
    if json::text(mother, "accountStatus") == "banned" || json::text(mother, "status") == "banned" {
        return "账号已封禁".to_owned();
    }
    if !json::truthy(json::at(mother, "email")) {
        return "缺少所有者邮箱".to_owned();
    }
    let has_credential = (json::truthy(json::at(mother, "password"))
        && (json::truthy(json::at(mother, "totp")) || json::truthy(json::at(mother, "secret"))))
        || json::truthy(json::at(mother, "refreshToken"))
        || json::arr(mother, "ownerAccounts").iter().any(|owner| {
            (json::truthy(json::at(owner, "password"))
                && (json::truthy(json::at(owner, "totp"))
                    || json::truthy(json::at(owner, "secret"))))
                || json::truthy(json::at(owner, "refreshToken"))
                || json::truthy(json::at(owner, "accessToken"))
        });
    if has_credential {
        String::new()
    } else {
        "缺少密码、2FA 或 refresh token".to_owned()
    }
}

/// 原 `shared/team-members.mjs` 的 `isTeamManagementAccount`：邮箱或 id 命中任一 Team 所有者身份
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

fn value_or_null(value: &Value) -> Value {
    if json::truthy(value) {
        value.clone()
    } else {
        Value::Null
    }
}

fn value_or_empty(value: &Value) -> Value {
    if json::truthy(value) {
        value.clone()
    } else {
        json_macro!("")
    }
}

/// 原 `result.status || (result.ok ? 200 : 502)`
fn fallback_status(result: &Value) -> i64 {
    let status = json::status(result);
    if status == 0 {
        if json::ok(result) { 200 } else { 502 }
    } else {
        i64::from(status)
    }
}

fn source_or(result: &Value, fallback: &str) -> Value {
    let source = json::at(result, "source");
    if json::truthy(source) {
        source.clone()
    } else {
        json_macro!(fallback)
    }
}

/// 原 `acquireMissingTeamJson`：给缺少 Team 管理凭据的母号批量取凭据
pub(crate) async fn acquire_missing_team_json(ctx: &Ctx, st: &mut State, job: &Job) -> Value {
    let mut missing: Vec<String> = Vec::new();
    for mother in &st.mothers {
        let workspace_id = json::text(mother, "accountId");
        let has_token = !workspace_id.is_empty()
            && managers::team_token_details(&json::text(mother, "accessToken"), &workspace_id)
                .is_some();
        if has_token {
            continue;
        }
        let mother_id = json::text(mother, "id");
        if !mother_id.is_empty() {
            missing.push(mother_id);
        }
    }

    let mut candidates: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for mother_id in &missing {
        let Some(mother) = st.mother(mother_id) else {
            continue;
        };
        let reason = team_acquire_skip_reason(mother);
        if !reason.is_empty() {
            let banned = json::text(mother, "accountStatus") == "banned"
                || json::text(mother, "status") == "banned";
            skipped.push(json_macro!({
                "id": json::at(mother, "id").clone(),
                "email": value_or_empty(json::at(mother, "email")),
                "ok": false,
                "skipped": true,
                "status": if banned { 409 } else { 400 },
                "code": if banned { "account_banned" } else { "credentials_required" },
                "message": reason,
            }));
            continue;
        }
        candidates.push(mother_id.clone());
    }

    let total = u64::try_from(missing.len()).unwrap_or(u64::MAX);
    job.progress(
        0,
        total,
        if missing.is_empty() {
            "没有缺少 JSON 的 Team"
        } else {
            "正在顺序获取缺少 JSON 的 Team 凭据"
        },
    );

    let mut attempted: Vec<Value> = Vec::with_capacity(candidates.len());
    let mut acquired_count = 0_u64;
    let mut failed_count = 0_u64;
    let mut cancelled = false;
    for (index, mother_id) in candidates.iter().enumerate() {
        if job.cancelled() {
            cancelled = true;
            break;
        }
        let before = st.mother(mother_id).cloned().unwrap_or(Value::Null);
        let (outcome, discovered) = if !json::truthy(json::at(&before, "accountId")) {
            let input = json_macro!({ "motherId": mother_id });
            let result = accounts::discover_and_save_team(ctx, st, &input).await;
            (result, true)
        } else {
            let options = json_macro!({
                "force": true,
                "allowCredentialLogin": true,
                "bypassCooldown": true,
            });
            let result = managers::recover_team_manager_token(ctx, st, mother_id, &options).await;
            (result, false)
        };
        let current = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| before.clone());
        let email = value_or_empty(json::at(&current, "email"));
        let id = json::at(&current, "id").clone();
        let result = if discovered {
            let mother = json::at(&outcome, "mother");
            json_macro!({
                "id": id,
                "motherId": id,
                "email": email,
                "ok": json::at(&outcome, "ok").as_bool() == Some(true),
                "status": fallback_status(&outcome),
                "code": value_or_null(json::at(&outcome, "code")),
                "message": value_or_null(json::at(&outcome, "message")),
                "needsInput": json::flag(&outcome, "needsInput"),
                "browserRequired": json::flag(&outcome, "browserRequired"),
                "teamName": json::text(mother, "teamName"),
                "accountId": json::text(mother, "accountId"),
                "source": "team_discover",
            })
        } else {
            json_macro!({
                "id": id,
                "motherId": id,
                "email": email,
                "ok": json::at(&outcome, "ok").as_bool() == Some(true),
                "status": fallback_status(&outcome),
                "code": value_or_null(json::at(&outcome, "code")),
                "message": value_or_null(json::at(&outcome, "message")),
                "needsInput": json::flag(&outcome, "needsInput"),
                "browserRequired": json::flag(&outcome, "browserRequired"),
                "teamName": model::team_display_name(&current),
                "accountId": value_or_empty(json::at(&current, "accountId")),
                "source": source_or(&outcome, "team_token_recovery"),
            })
        };
        if json::ok(&result) {
            acquired_count += 1;
        } else {
            failed_count += 1;
        }
        attempted.push(result);
        let done = u64::try_from(index + 1).unwrap_or(u64::MAX);
        job.progress(
            done,
            total,
            &format!("已处理 {done}/{total}，成功 {acquired_count}，失败 {failed_count}"),
        );
        if (index + 1) % 5 == 0 {
            ctx.checkpoint(st).await;
        }
    }

    let skipped_count = u64::try_from(skipped.len()).unwrap_or(u64::MAX);
    let partial = failed_count > 0 || skipped_count > 0 || cancelled;
    let cancel_note = if cancelled { "已取消，" } else { "" };
    let detail = format!(
        "{cancel_note}缺少 JSON {} 个，顺序处理，成功 {} 个，失败 {} 个，跳过 {} 个",
        missing.len(),
        acquired_count,
        failed_count,
        skipped.len()
    );
    st.add_history(
        "批量获取 Team JSON",
        &detail,
        if partial { "partial" } else { "success" },
        &Value::Null,
    );
    ctx.checkpoint(st).await;

    let attempted_count = attempted.len();
    let mut results = attempted;
    results.extend(skipped);
    json_macro!({
        "ok": !partial,
        "status": if partial { 207 } else { 200 },
        "message": format!("{cancel_note}成功 {acquired_count} 个，失败 {failed_count} 个，跳过 {skipped_count} 个"),
        "concurrency": 1,
        "totalMissing": missing.len(),
        "attempted": attempted_count,
        "acquired": acquired_count,
        "failed": failed_count,
        "skipped": skipped_count,
        "cancelled": cancelled,
        "results": results,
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

    use serde_json::json;

    use super::*;

    #[test]
    fn team_acquire_skip_reason_blocks_banned_and_missing_credentials() {
        assert_eq!(team_acquire_skip_reason(&Value::Null), "mother_not_found");
        assert_eq!(
            team_acquire_skip_reason(&json!({ "accountStatus": "banned" })),
            "账号已封禁"
        );
        assert_eq!(
            team_acquire_skip_reason(&json!({ "refreshToken": "RT_PLACEHOLDER" })),
            "缺少所有者邮箱"
        );
        assert_eq!(
            team_acquire_skip_reason(&json!({ "email": "owner@example.invalid" })),
            "缺少密码、2FA 或 refresh token"
        );
        assert_eq!(
            team_acquire_skip_reason(&json!({
                "email": "owner@example.invalid",
                "ownerAccounts": [{ "accessToken": "AT_PLACEHOLDER" }]
            })),
            ""
        );
        assert_eq!(
            team_acquire_skip_reason(&json!({
                "email": "owner@example.invalid",
                "password": "PASS_PLACEHOLDER",
                "secret": "TOTP_PLACEHOLDER"
            })),
            ""
        );
    }

    #[test]
    fn team_management_identity_match_trims_case_insensitive_email() {
        let identities = policy::team_management_identities(&[json!({
            "email": " Owner@Example.Invalid ",
            "ownerAccounts": [{
                "email": "second@example.invalid",
                "linkedFreeAccountId": " linked-child "
            }]
        })]);
        assert!(is_team_management_account(
            &json!({ "email": " OWNER@example.invalid ", "id": "other" }),
            &identities
        ));
        assert!(is_team_management_account(
            &json!({ "email": "free@example.invalid", "id": "linked-child" }),
            &identities
        ));
        assert!(!is_team_management_account(
            &json!({ "email": "free@example.invalid", "id": "child-free" }),
            &identities
        ));
    }

    #[test]
    fn free_batch_result_uses_login_message_and_never_copies_tokens() {
        let child = json!({
            "id": "child_1",
            "email": "child@example.invalid"
        });
        let acquired = json!({
            "ok": false,
            "status": 202,
            "code": "verification_required",
            "accessToken": "SECRET_AT",
            "child": { "login": { "message": "需要人工验证" } }
        });
        let result = free_auth_batch_result(&child, &acquired, &json!({ "skipped": true }));
        assert_eq!(result["ok"], false);
        assert_eq!(result["status"], 202);
        assert_eq!(result["message"], "需要人工验证");
        assert_eq!(result["skipped"], true);
        assert!(result.get("accessToken").is_none());

        let direct = free_auth_batch_result(
            &child,
            &json!({
                "ok": false,
                "status": 400,
                "message": "直接错误",
                "child": { "login": { "message": "登录错误" } }
            }),
            &Value::Null,
        );
        assert_eq!(direct["message"], "直接错误");
        assert_eq!(direct["needsInput"], false);
    }
}
