//! Team 检测与 RS 原生重新授权的衔接。
//! Team 授权被上游拒绝且未确认封禁的成员，为它在该 Team 对应的 RS 账号提交一次重新授权；
//! 是否真正入队、能否再次提交由重新授权模块按 RS 侧证据决定（每次异常只提交一次）。
//! 任务结束后由后台心跳排入复检：成功的解除自动重登停止标记并重新检测该成员，失败的记下结果不再重试

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    TeamService, auth,
    core::{Ctx, State},
    json::{self},
    model, rs, sync,
};

const FOLLOW_UP_INTERVAL: Duration = Duration::from_secs(60);
/// 提交后超过这么久仍未结束就停止跟踪，避免后台关闭时一直轮询
const FOLLOW_UP_LIMIT_MS: i64 = 24 * 60 * 60 * 1000;
static LAST_FOLLOW_UP: Mutex<Option<Instant>> = Mutex::new(None);

/// RS 侧明确不能自动处理、需要人工的跳过原因
const MANUAL_CODES: [&str; 9] = [
    "attempted",
    "review",
    "notes",
    "proxy",
    "identity",
    "paused",
    "ineligible",
    "ambiguous",
    "full",
];

pub(crate) struct NominationSummary {
    pub(crate) submitted: usize,
    pub(crate) inactive: bool,
}

/// 检测结果行里的 RS 重新授权结果是否需要人工处理
pub(crate) fn outcome_needs_manual(outcome: &Value) -> bool {
    outcome.is_object()
        && json::s(outcome, "outcome") == "skipped"
        && MANUAL_CODES.contains(&json::s(outcome, "code"))
}

fn team_scope_of(mother: &Value) -> String {
    let team = json::text(mother, "team");
    if team.is_empty() {
        json::text(mother, "accountId")
    } else {
        team
    }
}

/// 该成员对应的网关账号 ID：优先网关摘要（本 Team 的成员账号），
/// 其次本 Team 的旧推送记录与任一推送记录（同邮箱在网关只保留一个账号）
fn rs_account_for(child: &Value, mother_id: &str, workspace_id: &str) -> String {
    let summary = json::at(child, "gateway");
    let account_id = json::text(summary, "accountId");
    if !account_id.is_empty()
        && (json::s(summary, "role") == "member"
            || (!workspace_id.is_empty()
                && json::lower_at(summary, "workspaceId") == json::lower(workspace_id)))
    {
        return account_id;
    }
    let gateway = json::at(child, "rsGateway");
    let own = json::text(
        json::at(gateway, &rs::rs_scope_key("team", mother_id)),
        "rsAccountId",
    );
    if !own.is_empty() {
        return own;
    }
    gateway
        .as_object()
        .and_then(|entries| {
            entries
                .values()
                .map(|entry| json::text(entry, "rsAccountId"))
                .find(|id| !id.is_empty())
        })
        .unwrap_or_default()
}

/// 与重新授权模块回传的 `key` 一致
fn request_key(account: &str, email: &str) -> String {
    if account.is_empty() {
        format!("email:{email}")
    } else {
        account.to_owned()
    }
}

/// 已确认封禁的成员不提交：检测行、重登结果或本地记录任一处确认封禁
fn confirmed_banned(row: &Value, child: Option<&Value>) -> bool {
    let recovery = json::at(row, "tokenRecovery");
    json::flag(row, "banned")
        || json::flag(recovery, "banned")
        || json::s(recovery, "code") == "account_banned"
        || child.is_some_and(sync::child_is_banned)
}

fn skipped(code: &str, message: &str) -> Value {
    json!({ "outcome": "skipped", "code": code, "message": message })
}

/// 检测结束后为授权被拒且未封禁的成员提交 RS 重新授权，并把结果写进结果行的 `rsReauth`
pub(crate) async fn nominate_after_check(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    rows: &mut [Value],
) -> NominationSummary {
    let mut summary = NominationSummary {
        submitted: 0,
        inactive: false,
    };
    let Some((team_scope, workspace_id)) = st
        .mother(mother_id)
        .map(|mother| (team_scope_of(mother), json::text(mother, "accountId")))
    else {
        return summary;
    };
    let mut targets: Vec<(usize, String)> = Vec::new();
    let mut entries: Vec<(String, Value)> = Vec::new();
    for (index, row) in rows.iter_mut().enumerate() {
        let child_id = json::text(row, "id");
        let child = st.child(&child_id);
        if !json::flag(row, "authFailure") || confirmed_banned(row, child) {
            continue;
        }
        let account = child
            .map(|child| rs_account_for(child, mother_id, &workspace_id))
            .unwrap_or_default();
        let email = child
            .map(|child| json::lower_at(child, "email"))
            .unwrap_or_default();
        if account.is_empty() && email.is_empty() {
            json::set(
                row,
                "rsReauth",
                skipped("rs_account_unknown", "未找到该成员在此 Team 对应的 RS 账号"),
            );
            continue;
        }
        let key = request_key(&account, &email);
        if !entries.iter().any(|(known, _)| *known == key) {
            let mut entry = json!({});
            if !account.is_empty() {
                json::set(&mut entry, "accountId", json!(account));
            }
            if !email.is_empty() {
                json::set(&mut entry, "email", json!(email));
            }
            entries.push((key.clone(), entry));
        }
        targets.push((index, key));
    }
    if targets.is_empty() {
        return summary;
    }
    let request = json!({
        "accounts": entries.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
    });
    let (results, failure) = match ctx.reauth.reauthorize(request).await {
        Ok(reply) => {
            summary.inactive = json::flag(&reply, "inactive");
            (json::arr(&reply, "results").to_vec(), None)
        }
        Err(fault) => (Vec::new(), Some(fault.message)),
    };
    for (index, key) in &targets {
        let mut outcome = if let Some(message) = &failure {
            skipped(
                "reauth_unavailable",
                &format!("RS 重新授权提交失败：{message}"),
            )
        } else if summary.inactive {
            skipped("reauth_inactive", "重新授权后台处理已关闭，未提交")
        } else {
            results
                .iter()
                .find(|item| json::text(item, "key") == *key)
                .cloned()
                .unwrap_or_else(|| skipped("no_result", "重新授权模块未返回该账号的结果"))
        };
        let resolved = json::text(&outcome, "accountId");
        json::set(
            &mut outcome,
            "rsAccountId",
            if resolved.is_empty() {
                Value::Null
            } else {
                json!(resolved)
            },
        );
        json::del(&mut outcome, "accountId");
        json::del(&mut outcome, "key");
        if json::s(&outcome, "outcome") == "submitted" {
            summary.submitted = summary.submitted.saturating_add(1);
        }
        let Some(row) = rows.get_mut(*index) else {
            continue;
        };
        let child_id = json::text(row, "id");
        json::set(row, "rsReauth", outcome.clone());
        remember(st, &child_id, &team_scope, mother_id, &outcome);
    }
    summary
}

/// 把提交结果记到成员关系上：已入队的留给后台心跳跟踪；仍在跟踪的标记不被新的跳过结果覆盖
fn remember(st: &mut State, child_id: &str, team_scope: &str, mother_id: &str, outcome: &Value) {
    let kind = json::s(outcome, "outcome").to_owned();
    let code = json::text(outcome, "code");
    let request_id = json::text(outcome, "requestId");
    let account = json::text(outcome, "rsAccountId");
    st.update_child(child_id, |item| {
        if model::membership_for(item, team_scope).is_none() {
            return;
        }
        let Some(membership) = model::membership_for_mut(item, team_scope, false) else {
            return;
        };
        let current = json::at(membership, "rsReauth");
        let pending = json::s(current, "status") == "submitted";
        let marker = if matches!(kind.as_str(), "submitted" | "active") && !request_id.is_empty() {
            if pending && json::text(current, "requestId") == request_id {
                return;
            }
            json!({
                "status": "submitted",
                "requestId": request_id,
                "rsAccountId": account,
                "motherId": mother_id,
                "teamScope": team_scope,
                "message": json::text(outcome, "message"),
                "submittedAt": json::now_iso(),
            })
        } else if pending {
            return;
        } else if code == "rs_credential_ok" {
            Value::Null
        } else {
            json!({
                "status": "skipped",
                "code": code,
                "message": json::text(outcome, "message"),
                "rsAccountId": account,
                "motherId": mother_id,
                "at": json::now_iso(),
            })
        };
        json::set(membership, "rsReauth", marker);
    });
}

struct Pending {
    child_id: String,
    team_scope: String,
    mother_id: String,
    request_id: String,
    submitted_at: Option<i64>,
}

struct Finished {
    pending: Pending,
    status: String,
    message: String,
    finished_at: Option<i64>,
}

fn pending_markers(st: &State) -> Vec<Pending> {
    let mut found = Vec::new();
    for child in &st.children {
        let child_id = json::text(child, "id");
        for entry in json::arr(child, "workspaceHistory") {
            let marker = json::at(entry, "rsReauth");
            if json::s(marker, "status") != "submitted" || json::s(entry, "status") != "active" {
                continue;
            }
            let request_id = json::text(marker, "requestId");
            let team_scope = json::text(marker, "teamScope");
            if request_id.is_empty() || team_scope.is_empty() {
                continue;
            }
            found.push(Pending {
                child_id: child_id.clone(),
                team_scope,
                mother_id: json::text(marker, "motherId"),
                request_id,
                submitted_at: json::ms_at(marker, "submittedAt"),
            });
        }
    }
    found
}

fn follow_up_due() -> bool {
    let mut last = match LAST_FOLLOW_UP.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let due = last.is_none_or(|at| at.elapsed() >= FOLLOW_UP_INTERVAL);
    if due {
        *last = Some(Instant::now());
    }
    due
}

/// 后台心跳：已提交的 RS 重新授权有结束的，就排入一个复检任务；没有结束的不占用状态锁
pub(crate) async fn follow_up(service: &Arc<TeamService>) {
    if !follow_up_due() {
        return;
    }
    let pending = {
        let Ok(guard) = service.state.try_lock() else {
            return;
        };
        let Some(st) = guard.as_ref() else {
            return;
        };
        pending_markers(st)
    };
    if pending.is_empty() {
        return;
    }
    let ids = pending
        .iter()
        .map(|item| item.request_id.clone())
        .collect::<Vec<_>>();
    let Ok(states) = service.ctx.reauth.reauth_jobs(ids).await else {
        return;
    };
    let now = json::now_ms();
    let finished = pending
        .into_iter()
        .filter_map(|pending| {
            let state = json::at(&states, &pending.request_id);
            let status = json::text(state, "status");
            let expired = pending
                .submitted_at
                .is_some_and(|at| now.saturating_sub(at) > FOLLOW_UP_LIMIT_MS);
            if status.is_empty() || (matches!(status.as_str(), "queued" | "running") && !expired) {
                return None;
            }
            let (status, message) = if matches!(status.as_str(), "queued" | "running") {
                (
                    "stale".to_owned(),
                    "提交超过 24 小时仍未完成，已停止跟踪；请在重新授权页面核对".to_owned(),
                )
            } else {
                (status, json::text(state, "message"))
            };
            Some(Finished {
                pending,
                status,
                message,
                finished_at: json::int(state, "finishedAt"),
            })
        })
        .collect::<Vec<_>>();
    if finished.is_empty() || service.has_active_job() {
        return;
    }
    let _ = service.spawn_job(
        "rs-reauth-recheck",
        "RS 重新授权后复检",
        move |ctx, st, _job| Box::pin(async move { finish(ctx, st, finished).await }),
    );
}

fn final_status(status: &str) -> &'static str {
    match status {
        "success" => "success",
        "failed" => "failed",
        "review" => "review",
        "missing" | "stale" => "unknown",
        _ => "cancelled",
    }
}

fn status_text(status: &str) -> &'static str {
    match status {
        "success" => "成功",
        "failed" => "失败",
        "review" => "结果待核对",
        "unknown" => "结果未知",
        _ => "已取消或中断",
    }
}

async fn finish(ctx: &Ctx, st: &mut State, finished: Vec<Finished>) -> Value {
    let mut results = Vec::new();
    let mut all_ok = true;
    for item in finished {
        let Finished {
            pending,
            status,
            message,
            finished_at,
        } = item;
        let still_pending = st
            .child(&pending.child_id)
            .and_then(|child| model::membership_for(child, &pending.team_scope))
            .is_some_and(|membership| {
                let marker = json::at(membership, "rsReauth");
                json::s(marker, "status") == "submitted"
                    && json::text(marker, "requestId") == pending.request_id
            });
        if !still_pending {
            continue;
        }
        let outcome = final_status(&status);
        let message = if message.is_empty() && status == "missing" {
            "任务记录已不存在，结果未知；请在重新授权页面核对".to_owned()
        } else {
            message
        };
        let email = st
            .child(&pending.child_id)
            .map(|child| json::text(child, "email"))
            .unwrap_or_default();
        let mut recheck = Value::Null;
        let mut ok = false;
        if outcome == "success" {
            auth::release_team_auth_latch(st, &pending.child_id, &pending.team_scope);
            recheck =
                match sync::recheck_member(ctx, st, &pending.mother_id, &pending.child_id).await {
                    Some(row) => {
                        ok = json::at(&row, "ok").as_bool() == Some(true)
                            && !json::flag(&row, "banned");
                        let detail = if ok {
                            "复检通过".to_owned()
                        } else {
                            let resolution = json::text(&row, "resolution");
                            if resolution.is_empty() {
                                json::text(&row, "message")
                            } else {
                                resolution
                            }
                        };
                        json!({
                            "ok": ok,
                            "status": json::at(&row, "status").clone(),
                            "message": detail,
                            "at": json::now_iso(),
                        })
                    }
                    None => json!({
                        "ok": false,
                        "message": "母号或成员已不存在，未复检",
                        "at": json::now_iso(),
                    }),
                };
        }
        let finished_iso = finished_at.map_or_else(json::now_iso, json::iso_from_ms);
        let recheck_message = json::text(&recheck, "message");
        st.update_child(&pending.child_id, |child| {
            if model::membership_for(child, &pending.team_scope).is_none() {
                return;
            }
            if let Some(membership) = model::membership_for_mut(child, &pending.team_scope, false) {
                let marker = json::object_at(membership, "rsReauth");
                marker.insert("status".to_owned(), json!(outcome));
                marker.insert("message".to_owned(), json!(message));
                marker.insert("finishedAt".to_owned(), json!(finished_iso));
                marker.insert("recheck".to_owned(), recheck.clone());
            }
        });
        let detail = if outcome == "success" {
            format!("{email} RS 重新授权成功，自动复检：{recheck_message}")
        } else {
            format!(
                "{email} RS 重新授权{}：{message}；本次异常不再自动重试，需人工处理",
                status_text(outcome)
            )
        };
        st.add_history(
            "RS 重新授权复检",
            &detail,
            if ok { "success" } else { "partial" },
            &Value::Null,
        );
        all_ok &= ok;
        results.push(json!({
            "childId": pending.child_id,
            "email": email,
            "ok": ok,
            "status": outcome,
            "message": message,
            "resolution": if outcome == "success" {
                format!("RS 重新授权成功；复检：{recheck_message}")
            } else {
                format!("RS 重新授权{}，不再自动重试，需人工处理", status_text(outcome))
            },
            "recheck": recheck,
        }));
    }
    ctx.checkpoint(st).await;
    json!({
        "ok": all_ok,
        "status": if all_ok { 200 } else { 207 },
        "checked": results.len(),
        "results": results,
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use std::path::Path;

    use async_trait::async_trait;
    use gateway_fleet_kit::{
        Doc, Fault, FleetHost, HttpCall, HttpReply, HttpRoute, ProtocolRunner, RsPusher,
        RsReauthorizer, fault,
    };

    use super::*;

    /// 不连任何外部系统：出站与宿主调用一律失败，文档写入直接成功
    struct Offline;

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
        async fn http(&self, _: HttpRoute, _: HttpCall) -> Result<HttpReply, Fault> {
            Err(fault("offline"))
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

    struct Recorder {
        requests: Mutex<Vec<Value>>,
        reply: Value,
    }

    #[async_trait]
    impl RsReauthorizer for Recorder {
        async fn reauthorize(&self, request: Value) -> Result<Value, Fault> {
            self.requests.lock().unwrap().push(request);
            Ok(self.reply.clone())
        }
        async fn reauth_jobs(&self, _: Vec<String>) -> Result<Value, Fault> {
            Ok(json!({}))
        }
    }

    fn context(reauth: Arc<Recorder>) -> Ctx {
        Ctx::new(
            Arc::new(Offline),
            Arc::new(Offline),
            Arc::new(Offline),
            reauth,
        )
    }

    fn member(id: &str, email: &str, extra: &Value) -> Value {
        let mut child = json!({
            "id": id,
            "email": email,
            "password": "p",
            "totp": "JBSWY3DPEHPK3PXP",
            "status": "active",
            "workspaceHistory": [{ "team": "team-a", "status": "active" }],
        });
        if let Some(fields) = extra.as_object() {
            for (key, value) in fields {
                json::set(&mut child, key, value.clone());
            }
        }
        child
    }

    fn state(children: Vec<Value>) -> State {
        State::for_test(
            json!({}),
            vec![json!({ "id": "m1", "team": "team-a", "accountId": "ws-a" })],
            children,
        )
    }

    fn marker(st: &State, child_id: &str) -> Value {
        let child = st.child(child_id).unwrap();
        json::at(model::membership_for(child, "team-a").unwrap(), "rsReauth").clone()
    }

    #[tokio::test]
    async fn nominates_only_unbanned_auth_failures_and_maps_results_by_key() {
        let recorder = Arc::new(Recorder {
            requests: Mutex::new(Vec::new()),
            reply: json!({ "inactive": false, "results": [
                { "key": "acct_1", "accountId": "acct_1", "outcome": "submitted",
                  "code": "submitted", "message": "已提交 RS 重新授权", "requestId": "r1:acct_1" },
                { "key": "email:two@example.com", "outcome": "skipped", "code": "notes",
                  "message": "RS 账号备注不是 邮箱----密码----2FA" },
            ]}),
        });
        let ctx = context(Arc::clone(&recorder));
        let mut st = state(vec![
            member(
                "c1",
                "One@Example.com",
                &json!({ "rsGateway": { "team:m1": { "rsAccountId": "acct_1" } } }),
            ),
            member("c2", "two@example.com", &json!({})),
            member("c3", "three@example.com", &json!({})),
            member("c4", "four@example.com", &json!({ "banStatus": "banned" })),
            member("c5", "five@example.com", &json!({})),
        ]);
        let mut rows = vec![
            json!({ "id": "c1", "ok": false, "authFailure": true, "banned": false }),
            json!({ "id": "c2", "ok": false, "authFailure": true, "banned": false }),
            json!({ "id": "c3", "ok": false, "authFailure": true, "banned": false,
                    "tokenRecovery": { "attempted": true, "ok": false, "code": "account_banned" } }),
            json!({ "id": "c4", "ok": false, "authFailure": true, "banned": false }),
            json!({ "id": "c5", "ok": true, "authFailure": false, "banned": false }),
        ];
        let summary = nominate_after_check(&ctx, &mut st, "m1", &mut rows).await;
        assert_eq!(summary.submitted, 1);
        assert!(!summary.inactive);
        let requests = recorder.requests.lock().unwrap().clone();
        assert_eq!(
            requests,
            vec![json!({ "accounts": [
                { "accountId": "acct_1", "email": "one@example.com" },
                { "email": "two@example.com" },
            ]})]
        );
        assert_eq!(rows[0]["rsReauth"]["outcome"], "submitted");
        assert_eq!(rows[0]["rsReauth"]["rsAccountId"], "acct_1");
        assert!(rows[0]["rsReauth"].get("key").is_none());
        assert_eq!(rows[1]["rsReauth"]["code"], "notes");
        assert!(rows[1]["rsReauth"]["rsAccountId"].is_null());
        assert!(outcome_needs_manual(&rows[1]["rsReauth"]));
        for row in &rows[2..] {
            assert!(row.get("rsReauth").is_none());
        }
        let first = marker(&st, "c1");
        assert_eq!(first["status"], "submitted");
        assert_eq!(first["requestId"], "r1:acct_1");
        assert_eq!(first["teamScope"], "team-a");
        assert_eq!(first["motherId"], "m1");
        assert_eq!(marker(&st, "c2")["status"], "skipped");
        assert_eq!(
            pending_markers(&st)
                .iter()
                .map(|item| item.request_id.as_str())
                .collect::<Vec<_>>(),
            vec!["r1:acct_1"]
        );
    }

    #[tokio::test]
    async fn inactive_or_failed_submission_is_reported_but_not_manual() {
        let recorder = Arc::new(Recorder {
            requests: Mutex::new(Vec::new()),
            reply: json!({ "inactive": true, "results": [] }),
        });
        let ctx = context(recorder);
        let mut st = state(vec![member(
            "c1",
            "one@example.com",
            &json!({ "rsGateway": { "free": { "rsAccountId": "acct_free" } } }),
        )]);
        let mut rows = vec![json!({ "id": "c1", "ok": false, "authFailure": true })];
        let summary = nominate_after_check(&ctx, &mut st, "m1", &mut rows).await;
        assert!(summary.inactive);
        assert_eq!(summary.submitted, 0);
        assert_eq!(rows[0]["rsReauth"]["code"], "reauth_inactive");
        assert!(!outcome_needs_manual(&rows[0]["rsReauth"]));
    }

    #[test]
    fn gateway_account_is_preferred_over_legacy_push_record() {
        let member_account = member(
            "c1",
            "one@example.com",
            &json!({
                "gateway": { "accountId": "acct_gw", "role": "member", "workspaceId": "ws-a" },
                "rsGateway": { "team:m1": { "rsAccountId": "acct_old" } },
            }),
        );
        assert_eq!(rs_account_for(&member_account, "m1", "ws-a"), "acct_gw");
        let workspace_match = member(
            "c2",
            "two@example.com",
            &json!({
                "gateway": { "accountId": "acct_ws", "role": "pool", "workspaceId": "ws-a" },
            }),
        );
        assert_eq!(rs_account_for(&workspace_match, "m1", "ws-a"), "acct_ws");
        let other_workspace = member(
            "c3",
            "three@example.com",
            &json!({
                "gateway": { "accountId": "acct_other", "role": "pool", "workspaceId": "ws-b" },
                "rsGateway": { "team:m1": { "rsAccountId": "acct_legacy" } },
            }),
        );
        assert_eq!(
            rs_account_for(&other_workspace, "m1", "ws-a"),
            "acct_legacy"
        );
    }

    #[test]
    fn remember_keeps_tracked_submissions_and_clears_when_rs_is_healthy() {
        let mut st = state(vec![member("c1", "one@example.com", &json!({}))]);
        let submitted = json!({ "outcome": "submitted", "code": "submitted", "message": "已提交",
                                "requestId": "r1:acct_1", "rsAccountId": "acct_1" });
        remember(&mut st, "c1", "team-a", "m1", &submitted);
        let tracked = marker(&st, "c1");
        remember(
            &mut st,
            "c1",
            "team-a",
            "m1",
            &json!({ "outcome": "skipped", "code": "busy", "message": "仍有在途请求" }),
        );
        remember(
            &mut st,
            "c1",
            "team-a",
            "m1",
            &json!({ "outcome": "active", "code": "active", "requestId": "r1:acct_1" }),
        );
        assert_eq!(marker(&st, "c1"), tracked);
        st.update_child("c1", |child| {
            let membership = model::membership_for_mut(child, "team-a", false).unwrap();
            json::set(
                membership,
                "rsReauth",
                json!({ "status": "failed", "message": "登录失败" }),
            );
        });
        remember(
            &mut st,
            "c1",
            "team-a",
            "m1",
            &json!({ "outcome": "skipped", "code": "rs_credential_ok", "message": "无需重新授权" }),
        );
        assert!(marker(&st, "c1").is_null());
    }

    #[tokio::test]
    async fn finished_jobs_record_outcomes_and_successes_are_rechecked() {
        let recorder = Arc::new(Recorder {
            requests: Mutex::new(Vec::new()),
            reply: json!({ "results": [] }),
        });
        let ctx = context(recorder);
        let pending_marker = |request_id: &str| {
            json!({ "workspaceHistory": [{ "team": "team-a", "status": "active", "rsReauth": {
                "status": "submitted", "requestId": request_id, "rsAccountId": "acct",
                "motherId": "m1", "teamScope": "team-a", "submittedAt": json::now_iso(),
            }}]})
        };
        let mut second = member("c2", "two@example.com", &pending_marker("r2"));
        json::set(&mut second, "password", json!(""));
        let mut st = state(vec![
            member("c1", "one@example.com", &pending_marker("r1")),
            second,
        ]);
        let pending = pending_markers(&st);
        assert_eq!(pending.len(), 2);
        let finished = pending
            .into_iter()
            .map(|pending| {
                let success = pending.request_id == "r2";
                Finished {
                    pending,
                    status: if success { "success" } else { "failed" }.to_owned(),
                    message: if success { "" } else { "2FA 验证失败" }.to_owned(),
                    finished_at: Some(1_000),
                }
            })
            .collect::<Vec<_>>();
        let result = finish(&ctx, &mut st, finished).await;
        assert_eq!(result["checked"], 2);
        assert_eq!(result["ok"], false);
        let failed = marker(&st, "c1");
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["message"], "2FA 验证失败");
        let succeeded = marker(&st, "c2");
        assert_eq!(succeeded["status"], "success");
        assert_eq!(succeeded["recheck"]["ok"], false);
        let membership = model::membership_for(st.child("c2").unwrap(), "team-a").unwrap();
        assert_eq!(
            membership["teamAuthTerminal"]["code"],
            "credentials_required"
        );
        assert!(pending_markers(&st).is_empty());
        assert_eq!(
            st.history
                .iter()
                .filter(|entry| entry["action"] == "RS 重新授权复检")
                .count(),
            2
        );
    }
}
