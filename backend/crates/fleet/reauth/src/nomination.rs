//! Team 检测确认 OAuth 失效后提交的原生重新授权。
//! 只为 RS 侧同样确认凭据失效、资料齐全且空闲的账号入队；与后台自动授权共用尝试记录，
//! 每次异常只提交一次，失败或结果待核对后不再重复，恢复正常并冷却后才会处理新的失效
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）"
)]

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    DirectoryCache, Job, account_detail_optional, account_email_matches, automatic, detail,
    eligible,
    host::{self, fault, now},
    notes_valid, require_idle,
    sdk::{PluginFault, client::HostClient},
    summary,
};

const MAXIMUM_ACCOUNTS: usize = 50;
const MAXIMUM_ACTIVE_JOBS: usize = 100;
const KEPT_FINISHED_JOBS: usize = 100;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    accounts: Vec<Nominee>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Nominee {
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

/// 一个待提交的账号：优先按 RS 账号 ID 定位，ID 不存在时按邮箱在目录里唯一匹配
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) account_id: Option<String>,
    pub(crate) email: Option<String>,
}

impl Target {
    /// 结果里回传的匹配键：有 ID 时为 ID，否则为 `email:<小写邮箱>`
    fn key(&self) -> String {
        match (&self.account_id, &self.email) {
            (Some(id), _) => id.clone(),
            (None, Some(email)) => format!("email:{email}"),
            (None, None) => String::new(),
        }
    }
}

fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn valid_email(email: &str) -> bool {
    email.len() <= 254
        && email.contains('@')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// 解析并按匹配键去重；账号标识格式与手动提交相同
pub(crate) fn parse(request: Value) -> Result<Vec<Target>, PluginFault> {
    let request: Request =
        serde_json::from_value(request).map_err(|_| fault("重新授权提交格式无效"))?;
    if request.accounts.len() > MAXIMUM_ACCOUNTS {
        return Err(fault("一次最多提交 50 个账号"));
    }
    let mut targets: Vec<Target> = Vec::with_capacity(request.accounts.len());
    for nominee in request.accounts {
        let account_id = nominee.account_id.filter(|id| !id.is_empty());
        let email = nominee
            .email
            .map(|email| email.trim().to_lowercase())
            .filter(|email| !email.is_empty());
        if account_id
            .as_deref()
            .is_some_and(|id| !valid_account_id(id))
            || email.as_deref().is_some_and(|email| !valid_email(email))
            || (account_id.is_none() && email.is_none())
        {
            return Err(fault("账号标识无效"));
        }
        let target = Target { account_id, email };
        if !targets.iter().any(|known| known.key() == target.key()) {
            targets.push(target);
        }
    }
    Ok(targets)
}

/// RS 侧不允许自动提交的原因；`None` 与 `automatic::ready` 的判定一致
pub(crate) fn blocker(a: &Value) -> Option<(&'static str, String)> {
    if !eligible(a) {
        return Some((
            "ineligible",
            "不是 OpenAI OAuth 账号，未提交重新授权".to_owned(),
        ));
    }
    if a["status"] != "error" {
        return Some((
            "rs_credential_ok",
            format!(
                "RS 账号当前状态为 {}，不是凭据失效，无需重新授权",
                a["status"].as_str().unwrap_or("未知")
            ),
        ));
    }
    if !automatic::authentication_failed(a) {
        return Some((
            "rs_error_not_credential",
            format!(
                "RS 账号的异常是 {}，不是可自动处理的凭据失效",
                a["errorReason"].as_str().unwrap_or("未知")
            ),
        ));
    }
    if a["enabled"] != true && a["errorReason"] != "credential_invalid" {
        return Some((
            "paused",
            "RS 账号已手动停用，保留停用，未自动重新授权".to_owned(),
        ));
    }
    if !notes_valid(a) {
        return Some((
            "notes",
            "RS 账号备注不是 邮箱----密码----2FA，缺少登录资料，需人工补全".to_owned(),
        ));
    }
    if a["outboundProxyEndpoint"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        return Some((
            "proxy",
            "RS 账号未绑定固定代理，无法自动重新授权".to_owned(),
        ));
    }
    if !["userId", "accountId", "planType"]
        .iter()
        .all(|key| a[*key].as_str().is_some_and(|value| !value.is_empty()))
    {
        return Some((
            "identity",
            "RS 账号缺少用户、工作区或套餐信息，无法自动重新授权".to_owned(),
        ));
    }
    if require_idle(a).is_err() {
        return Some((
            "busy",
            "RS 账号仍有在途请求，本次未提交，下次检测再试".to_owned(),
        ));
    }
    None
}

fn hold_message(reason: &str) -> &'static str {
    match reason {
        "review" => "该账号上次授权结果待核对，未自动重新授权，需人工处理",
        "attempted" => "本次异常已自动重新授权过一次，不再重复提交，需人工处理",
        "cooldown" => "上次自动重新授权恢复后 6 小时内不重复提交",
        _ => "自动授权尝试记录已满，需人工核对",
    }
}

fn skipped(code: &str, message: &str) -> Value {
    json!({"outcome": "skipped", "code": code, "message": message})
}

/// 定位 RS 账号：ID 仍存在时用 ID；ID 缺失或已删除时按邮箱在目录里找唯一的 OpenAI OAuth 账号
async fn resolve(host: &HostClient, accounts: &[Value], target: &Target) -> Result<String, Value> {
    if let Some(id) = &target.account_id {
        match account_detail_optional(host, id).await {
            Ok(Some(account)) if eligible(&account) => return Ok(id.clone()),
            Ok(Some(_)) => {
                return Err(skipped(
                    "ineligible",
                    "不是 OpenAI OAuth 账号，未提交重新授权",
                ));
            }
            Ok(None) => {}
            Err(error) => {
                return Err(skipped(
                    "rs_unavailable",
                    &format!("RS 账号读取失败，本次未提交：{}", error.message),
                ));
            }
        }
    }
    let Some(email) = &target.email else {
        return Err(skipped("missing", "RS 中已没有该账号"));
    };
    let matches = accounts
        .iter()
        .filter(|account| eligible(account) && account_email_matches(account, email))
        .filter_map(|account| account["id"].as_str())
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [id] => Ok((*id).to_owned()),
        [] => Err(skipped("missing", "RS 中没有该邮箱的 OpenAI OAuth 账号")),
        _ => Err(skipped(
            "ambiguous",
            "RS 中有多个同邮箱账号，无法确定要重新授权的账号，需人工处理",
        )),
    }
}

/// 逐个判定并入队；结果顺序与 `targets` 一致，返回结果与是否有新任务
pub(crate) async fn submit(
    host: &HostClient,
    directory: &DirectoryCache,
    targets: &[Target],
) -> Result<(Value, bool), PluginFault> {
    let (mut queue, version) = host::load(host).await?;
    let timestamp = now();
    let accounts = directory.get(host).await?;
    queue.automation.observe_jobs(&queue.jobs, timestamp)?;
    queue.automation.observe(&accounts);
    let mut results = Vec::with_capacity(targets.len());
    let mut submitted = 0_usize;
    for target in targets {
        let mut outcome = match resolve(host, &accounts, target).await {
            Err(outcome) => outcome,
            Ok(id) => {
                let decided = consider(host, &mut queue, &id, timestamp).await?;
                if json_outcome(&decided) == "submitted" {
                    submitted = submitted.saturating_add(1);
                }
                let mut decided = decided;
                crate::json::set(&mut decided, "accountId", json!(id));
                decided
            }
        };
        crate::json::set(&mut outcome, "key", json!(target.key()));
        results.push(outcome);
    }
    if submitted > 0 {
        host::save_with_limit(host, &queue, version, 240 * 1024).await?;
        let _ = summary::sync_from_queue(host, &queue, None, None).await;
    }
    Ok((
        json!({"inactive": false, "results": results}),
        submitted > 0,
    ))
}

fn json_outcome(value: &Value) -> &str {
    value["outcome"].as_str().unwrap_or("")
}

/// 对一个已定位的 RS 账号判定是否入队；只有记录尝试与入队会改动 `queue`
async fn consider(
    host: &HostClient,
    queue: &mut crate::Queue,
    id: &str,
    timestamp: u64,
) -> Result<Value, PluginFault> {
    if let Some(job) = queue
        .jobs
        .iter()
        .rev()
        .find(|job| job.active() && job.account_id == id)
    {
        return Ok(json!({
            "outcome": "active",
            "code": "active",
            "message": "该账号已有进行中的重新授权任务",
            "requestId": job.request_id,
        }));
    }
    if queue.account_active(id) {
        return Ok(skipped("active", "该账号已在待处理的重新授权批次中"));
    }
    if queue.jobs.iter().filter(|job| job.active()).count() >= MAXIMUM_ACTIVE_JOBS {
        return Ok(skipped("queue_full", "重新授权队列已满，本次未提交"));
    }
    let a = match detail(host, id).await {
        Ok(a) => a,
        Err(error) => {
            return Ok(skipped(
                "rs_unavailable",
                &format!("RS 账号凭据状态读取失败，本次未提交：{}", error.message),
            ));
        }
    };
    if let Some((code, message)) = blocker(&a) {
        return Ok(skipped(code, &message));
    }
    if let Some(reason) = queue.automation.hold_reason(id, timestamp) {
        return Ok(skipped(reason, hold_message(reason)));
    }
    queue.automation.record_attempt(id, timestamp)?;
    let mut finished = queue.jobs.iter().filter(|job| !job.active()).count();
    queue.jobs.retain(|job| {
        if !job.active() && finished > KEPT_FINISHED_JOBS {
            finished -= 1;
            false
        } else {
            true
        }
    });
    let request_id = format!("{}:{id}", uuid::Uuid::new_v4());
    let mut job = Job::queued("", id.to_owned());
    job.request_id.clone_from(&request_id);
    job.message = "Team 检测确认 OAuth 失效，已自动提交重新授权".into();
    job.expected_revision = a["_credentialRevision"].as_u64();
    queue.jobs.push(job);
    Ok(json!({
        "outcome": "submitted",
        "code": "submitted",
        "message": "已提交 RS 重新授权",
        "requestId": request_id,
    }))
}

/// 按 `requestId` 读取任务状态；不存在的记为 `missing`
pub(crate) async fn job_states(
    host: &HostClient,
    request_ids: &[String],
) -> Result<Value, PluginFault> {
    let (queue, _) = host::load(host).await?;
    let mut states = serde_json::Map::new();
    for id in request_ids.iter().take(500) {
        let state = queue
            .jobs
            .iter()
            .find(|job| &job.request_id == id)
            .map_or_else(
                || json!({"status": "missing"}),
                |job| {
                    let mut state = json!({
                        "status": job.status,
                        "step": job.step,
                        "message": job.message,
                        "finishedAt": job.finished_at,
                    });
                    if let Some(outcome) = job.authorization_outcome() {
                        crate::json::set(&mut state, "outcome", json!(outcome.status));
                        if outcome.status == "account_banned"
                            && let Some(email) = outcome.import_email
                        {
                            crate::json::set(&mut state, "importEmail", json!(email));
                        }
                    }
                    state
                },
            );
        states.insert(id.clone(), state);
    }
    Ok(Value::Object(states))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn ready_account() -> Value {
        json!({
            "id": "acct_1",
            "provider": "openai",
            "authenticationKind": "oauth",
            "status": "error",
            "errorReason": "credential_expired",
            "enabled": true,
            "email": "user@example.com",
            "notes": "user@example.com----secret----JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP",
            "outboundProxyEndpoint": "socks5://127.0.0.1:1",
            "userId": "user-1",
            "accountId": "workspace-1",
            "planType": "team",
            "capacity": {"usedSlots": 0},
        })
    }

    #[test]
    fn blocker_matches_automatic_readiness() {
        let base = ready_account();
        assert!(blocker(&base).is_none());
        assert!(automatic::ready(&base));
        let variants: Vec<(&str, Value)> = vec![
            ("status", json!("normal")),
            ("errorReason", json!("account_banned")),
            ("errorReason", json!("access_token_expired")),
            ("enabled", json!(false)),
            ("notes", json!("user@example.com----secret")),
            ("outboundProxyEndpoint", json!("")),
            ("userId", json!("")),
            ("planType", Value::Null),
            ("capacity", json!({"usedSlots": 1})),
            ("provider", json!("anthropic")),
        ];
        for (key, value) in variants {
            let mut account = base.clone();
            crate::json::set(&mut account, key, value);
            assert_eq!(
                blocker(&account).is_none(),
                automatic::ready(&account),
                "{key}"
            );
            assert!(blocker(&account).is_some(), "{key}");
        }
    }

    #[test]
    fn invalid_credential_may_be_paused_and_expiry_needs_runtime_evidence() {
        let mut account = ready_account();
        crate::json::set(&mut account, "errorReason", json!("credential_invalid"));
        crate::json::set(&mut account, "enabled", json!(false));
        assert_eq!(
            blocker(&account).map(|(code, _)| code),
            Some("rs_error_not_credential")
        );
        crate::json::set(&mut account, "_credentialState", json!("invalid"));
        assert!(blocker(&account).is_none());
        assert!(automatic::ready(&account));
        let mut account = ready_account();
        crate::json::set(&mut account, "errorReason", json!("access_token_expired"));
        crate::json::set(&mut account, "_credentialState", json!("expired"));
        assert!(blocker(&account).is_none());
    }

    #[test]
    fn one_attempt_per_anomaly_until_recovery_and_cooldown() {
        let mut automation = automatic::Automation::default();
        assert_eq!(automation.hold_reason("a", 10), None);
        automation.record_attempt("a", 10).unwrap();
        assert_eq!(automation.hold_reason("a", 11), Some("attempted"));
        automation.observe(&[json!({"id": "a", "status": "error"})]);
        assert_eq!(automation.hold_reason("a", u64::MAX / 2), Some("attempted"));
        automation.observe(&[json!({"id": "a", "status": "normal", "errorReason": null})]);
        assert_eq!(automation.hold_reason("a", 12), Some("cooldown"));
        assert_eq!(automation.hold_reason("a", 10 + 6 * 60 * 60 * 1000), None);
    }

    #[test]
    fn parse_rejects_bad_ids_and_deduplicates() {
        let targets = parse(json!({"accounts": [
            {"accountId": "a"},
            {"accountId": "a", "email": "x@example.com"},
            {"email": " User@Example.com "},
            {"email": "user@example.com"},
            {"accountId": "b"},
        ]}))
        .unwrap();
        assert_eq!(
            targets.iter().map(Target::key).collect::<Vec<_>>(),
            vec!["a", "email:user@example.com", "b"]
        );
        assert!(parse(json!({"accounts": [{"accountId": "a b"}]})).is_err());
        assert!(parse(json!({"accounts": [{"accountId": ""}]})).is_err());
        assert!(parse(json!({"accounts": [{}]})).is_err());
        assert!(parse(json!({"accounts": [{"email": "not an email"}]})).is_err());
        assert!(parse(json!({"accounts": [], "extra": true})).is_err());
    }
}
