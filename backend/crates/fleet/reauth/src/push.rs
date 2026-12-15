//! Team 空间新建单个 OpenAI OAuth 网关账号的原生导入入口
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::{PluginFault, client::HostClient};
use crate::{
    host::{fault, now},
    import_profile, native_import,
    pool::{self, HostPool, HostRs, Lease, PoolApi, RsApi},
    recovery,
};
use serde::Deserialize;
use serde_json::{Value, json};

const VALIDATION_MESSAGE: &str = "新建网关账号请求不符合导入格式";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RequestEnvelope {
    submission_id: String,
    item: Value,
}

#[derive(Clone)]
struct PushSettings {
    enabled: bool,
    concurrency_limit: u64,
    weight: u64,
    group_ids: Vec<String>,
    notes: Option<String>,
}

#[derive(Clone)]
struct ValidatedPush {
    submission_id: String,
    email: String,
    // 取自请求令牌声明的用户与工作区，没有可解析的令牌时为空
    token_user_id: Option<String>,
    token_account_id: Option<String>,
    settings: PushSettings,
    account: Value,
}

#[allow(
    clippy::large_enum_variant,
    reason = "保持原插件 Processed 枚举形状与匹配方式"
)]
enum Processed {
    Ready {
        input: ValidatedPush,
        account_id: String,
        account: Value,
        // 仅测试读取，用来确认租约已绑定到新账号
        #[cfg_attr(not(test), allow(dead_code))]
        lease: Lease,
    },
    Failed(Value),
}

pub(crate) async fn handle(host: &HostClient, payload: &[u8]) -> Result<Value, PluginFault> {
    let pool_api = HostPool::new(host.clone());
    let rs_api = HostRs::new(host.clone());
    let processed = process(&pool_api, &rs_api, payload).await?;
    let (input, account_id, account) = match processed {
        Processed::Ready {
            input,
            account_id,
            account,
            lease: _,
        } => (input, account_id, account),
        Processed::Failed(reply) => return Ok(reply),
    };
    Ok(finish(host, &pool_api, &rs_api, &input, &account_id, &account).await)
}

async fn process<PoolImpl: PoolApi, RsImpl: RsApi>(
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    payload: &[u8],
) -> Result<Processed, PluginFault> {
    let value: Value =
        serde_json::from_slice(payload).map_err(|_| fault("新建网关账号请求不是合法 JSON"))?;
    let envelope: RequestEnvelope = match serde_json::from_value(value) {
        Ok(envelope) => envelope,
        Err(_) => {
            return Ok(Processed::Failed(failure(
                "validation",
                VALIDATION_MESSAGE,
                None,
            )));
        }
    };
    let input = match validate_request(envelope) {
        Ok(input) => input,
        Err(message) => {
            return Ok(Processed::Failed(failure("validation", message, None)));
        }
    };

    let existing = match rs_api.accounts_by_email(&input.email).await {
        Ok(accounts) => accounts,
        Err(_) => {
            return Ok(Processed::Failed(failure(
                "import_rejected",
                "RS 账号查询失败，未创建账号",
                None,
            )));
        }
    };
    if let Some(account) = existing
        .iter()
        .find(|account| account_email_matches(account, &input.email))
    {
        return Ok(Processed::Failed(failure(
            "exists",
            "RS 已存在同邮箱账号，未创建新账号",
            account["id"]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        )));
    }

    let request_key = format!("plugin:push:{}", input.submission_id);
    let tags = vec![
        "legacy_site:lac03".to_owned(),
        format!("plugin_job:{}", input.submission_id),
    ];
    let lease = match native_import::reserve_probed(pool_api, &request_key, &tags).await {
        Ok(lease) => lease,
        Err(error) => {
            let code = if error.message == pool::CAPACITY_EXHAUSTED_MESSAGE {
                "capacity"
            } else {
                "pool"
            };
            let message = if code == "capacity" {
                "代理池没有可用固定出口，未创建账号"
            } else {
                "代理池不可用或出口连续探测失败，未创建账号"
            };
            return Ok(Processed::Failed(failure(code, message, None)));
        }
    };
    let outbound_proxy_url = match pool::proxy_url(&lease) {
        Ok(url) => url,
        Err(_) => {
            return Ok(Processed::Failed(failure(
                "pool",
                "代理池租约缺少可用固定出口，未创建账号",
                None,
            )));
        }
    };
    let mut data = input.account.clone();
    crate::json::set(&mut data, "outboundProxyUrl", json!(outbound_proxy_url));
    let mut settings = json!({
        "enabled":false,
        "concurrencyLimit":input.settings.concurrency_limit,
        "weight":input.settings.weight,
        "groupIds":input.settings.group_ids,
    });
    if let Some(notes) = &input.settings.notes {
        crate::json::set(&mut settings, "notes", json!(notes));
    }
    let imported = rs_api
        .post(
            "/api/admin/accounts/import",
            json!({"provider":"openai","data":data,"settings":settings}),
        )
        .await;
    let receipt = imported.as_ref().ok().and_then(|reply| {
        reply["accountIds"]
            .as_array()
            .filter(|ids| ids.len() == 1)
            .and_then(|ids| ids.first().and_then(Value::as_str))
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    });
    let account_id = match receipt {
        Some(account_id) => account_id,
        None => match recover_imported(rs_api, &input.email, &lease).await {
            Some(account_id) => account_id,
            None => {
                return Ok(Processed::Failed(failure(
                    "import_rejected",
                    "RS 未确认导入结果，未取得账号；代理预留保留，由清扫核对后绑定或归还",
                    None,
                )));
            }
        },
    };

    if native_import::bind_reserved(pool_api, &lease.id, &account_id)
        .await
        .is_err()
    {
        return Ok(Processed::Failed(failure(
            "unresolved",
            "账号已创建，但固定代理绑定未确认，账号保持暂停",
            Some(account_id),
        )));
    }
    let account = match rs_api.detail(&account_id).await {
        Ok(account) => account,
        Err(_) => {
            return Ok(Processed::Failed(failure(
                "unresolved",
                "账号已创建，但账号详情读取失败，账号保持暂停",
                Some(account_id),
            )));
        }
    };
    if !verify_import_readback(&account_id, &account, &input) {
        return Ok(Processed::Failed(failure(
            "unresolved",
            "账号已创建，但身份、状态或凭据读回不一致，账号保持暂停",
            Some(account_id),
        )));
    }
    if native_import::verify_fixed_exit(rs_api, &account_id, &account, &lease)
        .await
        .is_err()
    {
        return Ok(Processed::Failed(failure(
            "unresolved",
            "账号已创建，但固定出口归属或独占校验未通过，账号保持暂停",
            Some(account_id),
        )));
    }
    Ok(Processed::Ready {
        input,
        account_id,
        account,
        lease,
    })
}

async fn finish<PoolImpl: PoolApi, RsImpl: RsApi>(
    host: &HostClient,
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    input: &ValidatedPush,
    account_id: &str,
    account: &Value,
) -> Value {
    let credential = match recovery::credential(host, account_id).await {
        Ok(credential) => credential,
        Err(_) => return unresolved(account_id),
    };
    let Some(revision) = account["_credentialRevision"]
        .as_u64()
        .filter(|value| *value > 0)
    else {
        return unresolved(account_id);
    };
    if credential.credential_revision != revision {
        return unresolved(account_id);
    }
    if !saved_identity_matches(&recovery::tokens(&credential), account) {
        return unresolved(account_id);
    }
    if account["planType"].as_str().is_some_and(|plan| {
        matches!(
            plan.trim().to_ascii_lowercase().as_str(),
            "pro" | "prolite" | crate::plans::BUSINESS_PROLITE
        )
    }) {
        return failure(
            "plan_unsupported",
            "实际套餐为 Pro/ProLite，新建时不按套餐归组和设置每日权重，账号保持暂停",
            Some(account_id.to_owned()),
        );
    }
    if native_import::ipv6_check(
        pool_api,
        rs_api,
        json!({"accountId":account_id,"credentialRevision":revision}),
    )
    .await
    .is_err()
    {
        return unresolved(account_id);
    }

    let expected = crate::settings(account);
    let applied = import_profile::apply_details_with_schedule(
        host,
        &Value::Null,
        account_id,
        &expected,
        revision,
        now(),
        Some((input.settings.concurrency_limit, input.settings.weight)),
    )
    .await;
    if applied.is_err() {
        return unresolved(account_id);
    }
    let after_details = match rs_api.detail(account_id).await {
        Ok(account) => account,
        Err(_) => return unresolved(account_id),
    };
    if after_details["id"] != account_id
        || after_details["enabled"] != false
        || after_details["capacity"]["usedSlots"].as_u64() != Some(0)
        || after_details["_credentialRevision"].as_u64() != Some(revision)
        || !group_ids_match(&after_details, &input.settings.group_ids)
        || !schedule_matches(
            &after_details,
            input.settings.concurrency_limit,
            input.settings.weight,
        )
        || input
            .settings
            .notes
            .as_deref()
            .is_some_and(|notes| after_details["notes"].as_str() != Some(notes))
    {
        return unresolved(account_id);
    }

    if input.settings.enabled {
        let before_enable = after_details;
        if rs_api
            .post(
                "/api/admin/accounts/batch-update",
                json!({"accountIds":[account_id],"enabled":true}),
            )
            .await
            .is_err()
        {
            return unresolved(account_id);
        }
        let enabled = match rs_api.detail(account_id).await {
            Ok(account) => account,
            Err(_) => return unresolved(account_id),
        };
        if enabled["enabled"] != true
            || enabled["_credentialRevision"].as_u64() != Some(revision)
            || !settings_except_enabled_equal(&before_enable, &enabled)
        {
            return unresolved(account_id);
        }
    }
    json!({"status":"succeeded","accountId":account_id})
}

fn validate_request(envelope: RequestEnvelope) -> Result<ValidatedPush, &'static str> {
    let submission_id = uuid::Uuid::parse_str(&envelope.submission_id)
        .map_err(|_| "新建网关账号提交标识无效")?
        .to_string();
    if envelope.item["provider"].as_str() != Some("openai") {
        return Err("只支持新建 OpenAI 网关账号");
    }
    let accounts = envelope.item["data"]["accounts"]
        .as_array()
        .ok_or("新建网关账号的账号列表缺失")?;
    if accounts.len() != 1 {
        return Err("每次只能新建一个网关账号");
    }
    let account = accounts
        .first()
        .ok_or("新建网关账号的账号格式无效")?
        .as_object()
        .ok_or("新建网关账号的账号格式无效")?
        .clone();
    let account = Value::Object(account);
    if account["platform"].as_str() != Some("openai") || account["type"].as_str() != Some("oauth") {
        return Err("只支持 OpenAI OAuth 账号");
    }
    let email = account["email"]
        .as_str()
        .filter(|value| {
            value.len() <= 254
                && value.matches('@').count() == 1
                && !value
                    .chars()
                    .any(|character| character.is_whitespace() || character.is_control())
        })
        .ok_or("新建网关账号的邮箱无效")?
        .to_owned();
    let credentials = account["credentials"]
        .as_object()
        .ok_or("新建网关账号的凭据缺失")?;
    let _ = required_nonempty_string(credentials.get("refresh_token"))?;
    // 只带 RT 的账号由 RS 经固定出口换取 AT，所以 AT 可以缺省。
    let _ = optional_nonempty_string(credentials.get("access_token"))?;
    let (token_user_id, token_account_id) = token_identity(credentials);

    let settings = envelope.item["settings"]
        .as_object()
        .ok_or("新建网关账号的设置缺失")?;
    let enabled = settings
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or("新建网关账号的启用状态无效")?;
    let concurrency_limit = settings
        .get("concurrencyLimit")
        .and_then(Value::as_u64)
        .filter(|value| (1..=1000).contains(value))
        .ok_or("新建网关账号的并发数无效")?;
    let weight = settings
        .get("weight")
        .and_then(Value::as_u64)
        .filter(|value| (1..=100).contains(value))
        .ok_or("新建网关账号的权重无效")?;
    let group_values = settings
        .get("groupIds")
        .and_then(Value::as_array)
        .ok_or("新建网关账号的分组列表无效")?;
    if group_values.len() > 20 {
        return Err("新建网关账号的分组数量超过上限");
    }
    let mut seen_groups = std::collections::BTreeSet::new();
    let mut group_ids = Vec::with_capacity(group_values.len());
    for group in group_values {
        let group = group.as_str().filter(|value| {
            (1..=128).contains(&value.len())
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        });
        let Some(group) = group else {
            return Err("新建网关账号的分组标识无效");
        };
        if !seen_groups.insert(group.to_owned()) {
            return Err("新建网关账号的分组标识重复");
        }
        group_ids.push(group.to_owned());
    }
    let notes = match settings.get("notes") {
        None => None,
        Some(Value::String(notes))
            if notes.len() <= 2000 && !notes.chars().any(char::is_control) =>
        {
            Some(notes.clone())
        }
        Some(_) => return Err("新建网关账号的备注无效"),
    };

    Ok(ValidatedPush {
        submission_id,
        email,
        token_user_id,
        token_account_id,
        settings: PushSettings {
            enabled,
            concurrency_limit,
            weight,
            group_ids,
            notes,
        },
        account,
    })
}

fn required_nonempty_string(value: Option<&Value>) -> Result<String, &'static str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or("新建网关账号的凭据字段缺失")
}

fn optional_nonempty_string(value: Option<&Value>) -> Result<Option<String>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(_) => Err("新建网关账号的凭据字段无效"),
    }
}

// 与旧管理适配器一致：期望的用户与工作区只取自请求令牌的声明（ID token 优先），
// 没有可解析的令牌就不核对。凭据里的 chatgpt_user_id、chatgpt_account_id 是调用方自己的记录，
// RS 导入不读取它们；team-rotation 缺少用户标识时会填入令牌主体，拿它核对会把正常账号留在暂停状态。
fn token_identity(
    credentials: &serde_json::Map<String, Value>,
) -> (Option<String>, Option<String>) {
    const AUTH: &str = "https://api.openai.com/auth";
    let auth = ["id_token", "access_token"].into_iter().find_map(|key| {
        let token = credentials.get(key)?.as_str()?;
        let claims = recovery::existing_claims(token).ok()?;
        claims.get(AUTH).filter(|auth| auth.is_object()).cloned()
    });
    let Some(auth) = auth else {
        return (None, None);
    };
    let text = |key: &str| {
        auth[key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (
        text("chatgpt_user_id").or_else(|| text("user_id")),
        text("chatgpt_account_id"),
    )
}

// 导入回执丢失或不完整时，只认领邮箱唯一且固定出口正是本次预留的账号，
// 这样不会把租约绑到同名的其他账号上。
async fn recover_imported<RsImpl: RsApi>(
    rs_api: &RsImpl,
    email: &str,
    lease: &Lease,
) -> Option<String> {
    let rows = rs_api.accounts_by_email(email).await.ok()?;
    let mut matching = rows
        .iter()
        .filter(|account| account_email_matches(account, email));
    let account_id = matching.next()?["id"]
        .as_str()
        .filter(|value| !value.is_empty())?
        .to_owned();
    if matching.next().is_some() {
        return None;
    }
    let account = rs_api.detail(&account_id).await.ok()?;
    native_import::account_uses_lease(&account, lease).then_some(account_id)
}

// 与旧管理适配器的已存凭据核验等价：AT 必须未过期，ID token 可以缺失；
// 存在的令牌其邮箱、用户、工作区、套餐都要与账号读回一致，且两枚令牌主体相同。
fn saved_identity_matches(tokens: &Value, account: &Value) -> bool {
    const AUTH: &str = "https://api.openai.com/auth";
    let (Some(email), Some(user), Some(plan)) = (
        account["email"].as_str(),
        account["userId"].as_str(),
        account["planType"].as_str(),
    ) else {
        return false;
    };
    if tokens["refresh_token"]
        .as_str()
        .is_none_or(|value| value.is_empty())
    {
        return false;
    }
    let mut subjects = Vec::new();
    for (key, required) in [("access_token", true), ("id_token", false)] {
        let Some(token) = tokens[key].as_str().filter(|value| !value.is_empty()) else {
            if required {
                return false;
            }
            continue;
        };
        let claims = if required {
            recovery::claims(token)
        } else {
            recovery::existing_claims(token)
        };
        let Ok(claims) = claims else {
            return false;
        };
        let auth = &claims[AUTH];
        let token_email = claims["email"]
            .as_str()
            .or_else(|| claims["https://api.openai.com/profile"]["email"].as_str());
        if !token_email.is_some_and(|value| value.eq_ignore_ascii_case(email))
            || auth["chatgpt_user_id"]
                .as_str()
                .or_else(|| auth["user_id"].as_str())
                != Some(user)
            || auth["chatgpt_account_id"] != account["accountId"]
            || !auth["chatgpt_plan_type"]
                .as_str()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case(plan.trim()))
            || !claims["sub"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        {
            return false;
        }
        subjects.push(claims["sub"].clone());
    }
    subjects.windows(2).all(|pair| pair.first() == pair.get(1))
}

fn verify_import_readback(account_id: &str, account: &Value, input: &ValidatedPush) -> bool {
    account["id"] == account_id
        && account["provider"] == "openai"
        && account["authenticationKind"] == "oauth"
        && account["enabled"] == false
        && account["capacity"]["usedSlots"].as_u64() == Some(0)
        && account_email_matches(account, &input.email)
        && input
            .token_user_id
            .as_deref()
            .is_none_or(|user| account["userId"].as_str() == Some(user))
        && input
            .token_account_id
            .as_deref()
            .is_none_or(|workspace| account["accountId"].as_str() == Some(workspace))
        && account["hasRefreshToken"] == true
        && match input.settings.notes.as_deref() {
            Some(notes) => account["notes"].as_str() == Some(notes),
            None => true,
        }
}

fn account_email_matches(account: &Value, email: &str) -> bool {
    account["email"]
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case(email))
}

fn group_ids_match(account: &Value, requested: &[String]) -> bool {
    let Some(groups) = account["groups"].as_array() else {
        return false;
    };
    let actual: Option<std::collections::BTreeSet<&str>> = groups
        .iter()
        .map(|group| group["id"].as_str().filter(|id| !id.is_empty()))
        .collect();
    let expected: std::collections::BTreeSet<&str> = requested.iter().map(String::as_str).collect();
    actual.as_ref() == Some(&expected)
}

fn schedule_matches(account: &Value, concurrency_limit: u64, weight: u64) -> bool {
    account["concurrencyLimit"].as_u64() == Some(concurrency_limit)
        && account["weight"].as_u64() == Some(weight)
}

fn settings_except_enabled_equal(left: &Value, right: &Value) -> bool {
    let mut left = crate::settings(left);
    let mut right = crate::settings(right);
    let (Some(left), Some(right)) = (left.as_object_mut(), right.as_object_mut()) else {
        return false;
    };
    left.remove("enabled");
    right.remove("enabled");
    left == right
}

fn unresolved(account_id: &str) -> Value {
    failure(
        "unresolved",
        "账号已创建，但绑定、读回或核验未通过，账号保持暂停",
        Some(account_id.to_owned()),
    )
}

fn failure(code: &'static str, message: &'static str, account_id: Option<String>) -> Value {
    let mut reply = json!({"status":"failed","code":code,"message":message});
    if let Some(account_id) = account_id {
        crate::json::set(&mut reply, "accountId", json!(account_id));
    }
    reply
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;
    use crate::native_import::tests::{FakePool, FakeRs};
    use crate::pool::consumer_ref;

    fn valid_payload() -> Value {
        json!({
            "submissionId":"12345678-1234-4234-9234-123456789012",
            "item":{
                "provider":"openai",
                "settings":{
                    "enabled":true,
                    "concurrencyLimit":5,
                    "weight":1,
                    "groupIds":["grp_one"],
                    "notes":"fixture@example.invalid----password----JBSWY3DPEHPK3PXP"
                },
                "data":{"accounts":[{
                    "name":"fixture@example.invalid",
                    "email":"fixture@example.invalid",
                    "platform":"openai",
                    "type":"oauth",
                    "credentials":{
                        "access_token":"fixture-access",
                        "refresh_token":"fixture-refresh",
                        "chatgpt_account_id":"workspace_fixture",
                        "chatgpt_user_id":"user_fixture",
                        "plan_type":"team",
                        "id_token":"fixture-id"
                    },
                    "customMarker":"must-survive"
                }]}
            }
        })
    }

    fn account_fixture(port: u16) -> Value {
        json!({
            "id":"acct_fixture",
            "provider":"openai",
            "authenticationKind":"oauth",
            "enabled":false,
            "capacity":{"usedSlots":0},
            "email":"fixture@example.invalid",
            "userId":"user_fixture",
            "accountId":"workspace_fixture",
            "planType":"team",
            "hasRefreshToken":true,
            "notes":"fixture@example.invalid----password----JBSWY3DPEHPK3PXP",
            "outboundProxyId":"proxy_fixture",
            "outboundProxyEndpoint":format!("http://127.0.0.1:{port}/"),
            "_credentialRevision":7,
            "groups":[{"id":"grp_one","name":"Fixture","enabled":true}]
        })
    }

    fn import_success(rs_api: &mut FakeRs, port: u16) {
        rs_api.import_account = Some("acct_fixture".into());
        rs_api.detail_account = account_fixture(port);
        rs_api.members = vec![json!({"id":"acct_fixture"})];
        rs_api.usage = vec![(format!("http://127.0.0.1:{port}/"), 1)];
    }

    async fn failed_code(payload: Value) -> (Value, usize) {
        let pool_api = FakePool::new(0);
        let rs_api = FakeRs::new();
        let processed = process(&pool_api, &rs_api, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        let Processed::Failed(reply) = processed else {
            panic!("fixture unexpectedly succeeded");
        };
        (reply, pool_api.reserve_count())
    }

    #[tokio::test]
    async fn existing_email_fails_before_reservation() {
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        rs_api.accounts = vec![json!({
            "id":"acct_existing",
            "email":"FIXTURE@example.invalid"
        })];
        let processed = process(
            &pool_api,
            &rs_api,
            &serde_json::to_vec(&valid_payload()).unwrap(),
        )
        .await
        .unwrap();
        let Processed::Failed(reply) = processed else {
            panic!("existing account must fail");
        };
        assert_eq!(reply["code"], "exists");
        assert_eq!(reply["accountId"], "acct_existing");
        assert_eq!(pool_api.reserve_count(), 0);
        assert_eq!(rs_api.directory_reads.get(), 0);
    }

    #[tokio::test]
    async fn rs_import_failure_keeps_the_reservation() {
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        rs_api.import_fails = true;
        let processed = process(
            &pool_api,
            &rs_api,
            &serde_json::to_vec(&valid_payload()).unwrap(),
        )
        .await
        .unwrap();
        let Processed::Failed(reply) = processed else {
            panic!("import failure must fail");
        };
        assert_eq!(reply["code"], "import_rejected");
        assert!(reply.get("accountId").is_none());
        assert_eq!(pool_api.reserved_count(), 1);
        assert!(!pool_api.cancelled().iter().any(|id| id == "ls_fixture_1"));
    }

    #[tokio::test]
    async fn success_binds_the_lease_and_preserves_the_account_document() {
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        import_success(&mut rs_api, 25002);
        let processed = process(
            &pool_api,
            &rs_api,
            &serde_json::to_vec(&valid_payload()).unwrap(),
        )
        .await
        .unwrap();
        let Processed::Ready {
            account_id, lease, ..
        } = processed
        else {
            panic!("fixture should import");
        };
        assert_eq!(account_id, "acct_fixture");
        assert_eq!(pool_api.lease(&lease.id).state, "active");
        let reference = consumer_ref("acct_fixture");
        assert_eq!(
            pool_api.lease(&lease.id).consumer_ref.as_deref(),
            Some(reference.as_str())
        );
        let bodies = rs_api.bodies.borrow();
        let imported = bodies
            .iter()
            .find(|body| body["data"]["credentials"]["refresh_token"] == "fixture-refresh")
            .expect("import body missing");
        assert_eq!(
            imported["data"]["outboundProxyUrl"],
            "http://fixture-user:fixture-pass@127.0.0.1:25002"
        );
        assert_eq!(imported["settings"]["enabled"], false);
        assert_eq!(imported["data"]["customMarker"], "must-survive");
        assert_eq!(
            imported["data"]["credentials"]["access_token"],
            "fixture-access"
        );
    }

    #[tokio::test]
    async fn identity_mismatch_is_unresolved_without_cancelling() {
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        import_success(&mut rs_api, 25002);
        rs_api.detail_account["userId"] = json!("different-user");
        let mut payload = valid_payload();
        payload["item"]["data"]["accounts"][0]["credentials"]["access_token"] =
            json!(token(claims("user_fixture", "team", now() / 1000 + 3600)));
        let processed = process(&pool_api, &rs_api, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        let Processed::Failed(reply) = processed else {
            panic!("identity mismatch must fail");
        };
        assert_eq!(reply["code"], "unresolved");
        assert_eq!(reply["accountId"], "acct_fixture");
        assert_eq!(pool_api.lease("ls_fixture_1").state, "active");
        assert!(pool_api.cancelled().is_empty());
    }

    #[tokio::test]
    async fn caller_identity_fields_do_not_block_a_matching_account() {
        // team-rotation 缺少用户标识时会把令牌主体填进 chatgpt_user_id
        let mut payload = valid_payload();
        let credentials = &mut payload["item"]["data"]["accounts"][0]["credentials"];
        credentials["chatgpt_user_id"] = json!("auth0|fixture-subject");
        credentials["chatgpt_account_id"] = json!("not-the-workspace");
        credentials["access_token"] =
            json!(token(claims("user_fixture", "team", now() / 1000 + 3600)));
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        import_success(&mut rs_api, 25002);
        let processed = process(&pool_api, &rs_api, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        assert!(matches!(processed, Processed::Ready { .. }));
    }

    #[tokio::test]
    async fn shared_exit_is_unresolved_without_cancelling() {
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        import_success(&mut rs_api, 25002);
        rs_api.usage = vec![("http://127.0.0.1:25002/".into(), 2)];
        let processed = process(
            &pool_api,
            &rs_api,
            &serde_json::to_vec(&valid_payload()).unwrap(),
        )
        .await
        .unwrap();
        let Processed::Failed(reply) = processed else {
            panic!("shared exit must fail");
        };
        assert_eq!(reply["code"], "unresolved");
        assert_eq!(reply["accountId"], "acct_fixture");
        assert_eq!(pool_api.lease("ls_fixture_1").state, "active");
        assert!(pool_api.cancelled().is_empty());
    }

    #[tokio::test]
    async fn validation_rejects_bad_shapes_before_reservation() {
        let mut multiple = valid_payload();
        multiple["item"]["data"]["accounts"] = json!([
            multiple["item"]["data"]["accounts"][0].clone(),
            multiple["item"]["data"]["accounts"][0].clone()
        ]);
        let mut provider = valid_payload();
        provider["item"]["provider"] = json!("other");
        let mut missing_refresh = valid_payload();
        missing_refresh["item"]["data"]["accounts"][0]["credentials"]
            .as_object_mut()
            .unwrap()
            .remove("refresh_token");
        let mut bad_groups = valid_payload();
        bad_groups["item"]["settings"]["groupIds"] = json!(["not/allowed"]);
        for payload in [multiple, provider, missing_refresh, bad_groups] {
            let (reply, reserve_calls) = failed_code(payload).await;
            assert_eq!(reply["code"], "validation");
            assert_eq!(reserve_calls, 0);
        }
    }

    #[test]
    fn enable_comparison_ignores_only_enabled() {
        let paused = account_fixture(25002);
        let mut enabled = paused.clone();
        enabled["enabled"] = json!(true);
        assert!(settings_except_enabled_equal(&paused, &enabled));
        enabled["concurrencyLimit"] = json!(6);
        assert!(!settings_except_enabled_equal(&paused, &enabled));
    }

    #[test]
    fn group_sets_ignore_order_but_not_membership() {
        let account = json!({"groups":[
            {"id":"grp_two"},
            {"id":"grp_one"}
        ]});
        assert!(group_ids_match(
            &account,
            &["grp_one".into(), "grp_two".into()]
        ));
        assert!(!group_ids_match(&account, &["grp_one".into()]));
    }

    #[test]
    fn schedule_must_equal_the_requested_values() {
        let team = json!({"planType":"team","concurrencyLimit":7,"weight":3});
        assert!(schedule_matches(&team, 7, 3));
        assert!(!schedule_matches(&team, 5, 1));
    }

    fn token(claims: Value) -> String {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        format!(
            "h.{}.s",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        )
    }

    fn claims(user: &str, plan: &str, expires: u64) -> Value {
        json!({
            "exp":expires,
            "sub":"subject_fixture",
            "email":"Fixture@example.invalid",
            "https://api.openai.com/auth":{
                "chatgpt_user_id":user,
                "chatgpt_account_id":"workspace_fixture",
                "chatgpt_plan_type":plan
            }
        })
    }

    #[test]
    fn saved_identity_accepts_a_missing_id_token_but_not_a_mismatch() {
        let account = account_fixture(25002);
        let fresh = now() / 1000 + 3600;
        let access = token(claims("user_fixture", "team", fresh));
        let saved = |access: &str, id: Option<String>| json!({"access_token":access,"refresh_token":"fixture-refresh","id_token":id});
        assert!(saved_identity_matches(&saved(&access, None), &account));
        // ID token 只核对身份，不要求未过期
        let stale_id = token(claims("user_fixture", "team", 1));
        assert!(saved_identity_matches(
            &saved(&access, Some(stale_id)),
            &account
        ));
        let other_plan = token(claims("user_fixture", "free", fresh));
        assert!(!saved_identity_matches(
            &saved(&access, Some(other_plan)),
            &account
        ));
        let other_user = token(claims("user_other", "team", fresh));
        assert!(!saved_identity_matches(&saved(&other_user, None), &account));
        let expired = token(claims("user_fixture", "team", 1));
        assert!(!saved_identity_matches(&saved(&expired, None), &account));
        assert!(!saved_identity_matches(
            &json!({"access_token":access,"refresh_token":null,"id_token":null}),
            &account
        ));
    }

    #[tokio::test]
    async fn refresh_only_credentials_pass_validation() {
        let mut payload = valid_payload();
        let credentials = payload["item"]["data"]["accounts"][0]["credentials"]
            .as_object_mut()
            .unwrap();
        credentials.remove("access_token");
        credentials.remove("chatgpt_user_id");
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        import_success(&mut rs_api, 25002);
        let processed = process(&pool_api, &rs_api, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        assert!(matches!(processed, Processed::Ready { .. }));
    }
}
