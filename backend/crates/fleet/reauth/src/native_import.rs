//! 插件进程内的新号导入、固定出口校验与遗留预留清扫
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::sdk::PluginFault;
use crate::{
    Queue,
    host::{fault, now},
    pool::{self, Lease, PoolApi, RsApi, consumer_ref},
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

const PROBE_ATTEMPTS: usize = 8;
const BIND_ATTEMPTS: usize = 3;
const RENEW_WINDOW_SECONDS: f64 = 300.0;
// 预留默认有效 1800 秒。剩余不超过这个值，说明预留或最近一次续期已过去至少 15 分钟。
// 这段时间有两个作用：RS 侧不可能还有在途的完成请求（取消不轮换凭据，过早取消会让端口被
// 两个账号共用）；登录失败的出口先冷却，不会紧接着分给下一个账号（代理池按端口从小到大分配，
// 立即归还等于让下一个账号马上接手同一个出口）。
const CANCEL_REMAINING_SECONDS: f64 = 900.0;
const CLEANUP_MIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
// 到期处理需要读一次完整账号目录（每百个账号约 1.3 秒），上限要留够余量。
const CLEANUP_MAX_RUN: std::time::Duration = std::time::Duration::from_secs(45);
static LAST_CLEANUP_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn start<PoolImpl: PoolApi, RsImpl: RsApi>(
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    body: Value,
) -> Result<Value, PluginFault> {
    let email = body["email"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 254)
        .ok_or_else(|| fault("导入邮箱无效"))?;
    let request_id = body["requestId"]
        .as_str()
        .filter(|value| valid_request_id(value))
        .ok_or_else(|| fault("导入请求标识无效"))?;
    let existing = rs_api.accounts_by_email(email).await?;
    if existing
        .iter()
        .any(|account| account_email_matches(account, email))
    {
        return Err(fault("RS 已存在同邮箱账号，未分配新代理"));
    }

    let request_key = format!("plugin:oauth:{request_id}");
    let tags = vec![
        "legacy_site:lac03".to_owned(),
        format!("plugin_job:{request_id}"),
    ];
    let lease = reserve_probed(pool_api, &request_key, &tags).await?;
    let outbound_proxy_url = pool::proxy_url(&lease)?;
    let started = rs_api
        .post(
            "/api/admin/accounts/oauth/start",
            json!({
                "provider":"openai",
                "name":email,
                "outboundProxyUrl":outbound_proxy_url,
            }),
        )
        .await;
    let mut started = match started {
        Ok(value) => value,
        Err(_) => {
            let cancelled = pool_api.cancel(&lease.id, "start_failed").await.is_ok();
            return Err(fault(if cancelled {
                "RS 原生 OAuth 启动失败，代理预留已取消，账号保持暂停"
            } else {
                "RS 原生 OAuth 启动失败且代理预留取消未确认，请核对代理池"
            }));
        }
    };
    if !started.is_object() {
        let _ = pool_api.cancel(&lease.id, "start_failed").await;
        return Err(fault("RS 原生 OAuth 启动回执格式无效，账号保持暂停"));
    }
    crate::json::set(
        &mut started,
        "outboundProxyUrl",
        json!(pool::proxy_url(&lease)?),
    );
    crate::json::set(&mut started, "leaseId", json!(lease.id));
    Ok(started)
}

// 预留与探测必须成对处理：探测失败先取消，再用同一 requestKey 重试。调用方保留原错误映射，
// 以免把容量耗尽、流程冲突和普通出口故障混成同一种回执。
pub(crate) async fn reserve_probed<PoolImpl: PoolApi>(
    pool_api: &PoolImpl,
    request_key: &str,
    tags: &[String],
) -> Result<Lease, PluginFault> {
    let mut selected = None;
    for attempt in 0..PROBE_ATTEMPTS {
        let reply = pool_api.reserve(request_key, tags).await?;
        if reply.leases.len() != 1 {
            return Err(fault("代理池预留数量异常，未创建授权流程"));
        }
        let Some(lease) = reply.leases.first().cloned() else {
            return Err(fault("代理池预留数量异常，未创建授权流程"));
        };
        if lease.state != "reserved" {
            if reply.replayed && lease.state == "active" {
                return Err(fault("该导入请求已绑定固定出口，请核对已有账号"));
            }
            return Err(fault("代理池预留状态异常，未创建授权流程"));
        }
        match pool_api.probe(&lease.id).await {
            Ok(probed) => {
                selected = Some(probed);
                break;
            }
            Err(_) => {
                if pool_api.cancel(&lease.id, "probe_failed").await.is_err() {
                    return Err(fault(
                        "代理出口探测失败且预留取消失败，请核对该任务和代理池状态",
                    ));
                }
                if attempt + 1 == PROBE_ATTEMPTS {
                    return Err(fault("代理出口连续 8 次探测失败，预留已取消，账号保持暂停"));
                }
            }
        }
    }
    selected.ok_or_else(|| fault("代理出口探测未完成，账号保持暂停"))
}

// RS 已返回账号后绑定失败不能取消租约；重试只覆盖短暂的探测/绑定竞争。
pub(crate) async fn bind_reserved<PoolImpl: PoolApi>(
    pool_api: &PoolImpl,
    lease_id: &str,
    account_id: &str,
) -> Result<(), PluginFault> {
    let reference = consumer_ref(account_id);
    for attempt in 0..BIND_ATTEMPTS {
        if pool_api.probe(lease_id).await.is_ok()
            && pool_api.activate(lease_id, &reference).await.is_ok()
        {
            return Ok(());
        }
        if attempt + 1 < BIND_ATTEMPTS {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
    Err(fault("固定代理绑定未确认，租约未取消，请核对账号"))
}

pub(crate) async fn complete<PoolImpl: PoolApi, RsImpl: RsApi>(
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    mut body: Value,
) -> Result<Value, PluginFault> {
    let object = body
        .as_object_mut()
        .ok_or_else(|| fault("OAuth 完成参数无效"))?;
    let lease_id = object
        .get("leaseId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fault("OAuth 完成缺少代理预留标识"))?
        .to_owned();
    object.remove("leaseId");
    let settings = object
        .get_mut("settings")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| fault("OAuth 完成缺少账号设置"))?;
    settings.insert("enabled".into(), Value::Bool(false));

    let mut lease = pool_api.get_lease(&lease_id).await?;
    if lease.state != "reserved" || !lease.has_credentials() {
        return Err(fault("代理预留已失效或缺少认证，账号保持暂停"));
    }
    let expires_at = lease
        .expires_at
        .ok_or_else(|| fault("代理预留有效期缺失，账号保持暂停"))?;
    if expires_at - unix_seconds() < RENEW_WINDOW_SECONDS {
        lease = pool_api.renew(&lease.id, &renewal_key(&lease)).await?;
        if lease.state != "reserved" || !lease.has_credentials() {
            return Err(fault("代理预留续期未确认，账号保持暂停"));
        }
    }
    if lease
        .expires_at
        .is_none_or(|expires_at| expires_at - unix_seconds() < RENEW_WINDOW_SECONDS)
    {
        return Err(fault("代理预留剩余时间不足，未提交授权结果，请重新导入"));
    }

    let result = rs_api
        .post("/api/admin/accounts/oauth/complete", body)
        .await?;
    let account_id = result["accountId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fault("RS 完成 OAuth 后未返回账号，请核对授权结果"))?
        .to_owned();

    if bind_reserved(pool_api, &lease.id, &account_id)
        .await
        .is_err()
    {
        return Err(fault(
            "RS 已保存账号，但固定代理绑定未确认；租约未取消，请核对该账号",
        ));
    }

    let account = rs_api.detail(&account_id).await?;
    verify_fixed_exit(rs_api, &account_id, &account, &lease).await?;
    Ok(result)
}

// 代理成员检查只覆盖账号关联的那一条记录；同一出口可能还有无人引用或其他账号引用的记录，
// 因此有代理记录时还要按出口汇总账号数，无代理记录时退化为完整账号目录核对。
pub(crate) async fn verify_fixed_exit<RsImpl: RsApi>(
    rs_api: &RsImpl,
    account_id: &str,
    account: &Value,
    lease: &Lease,
) -> Result<(), PluginFault> {
    if !account_uses_lease(account, lease) {
        return Err(fault("RS 账号固定代理与预留不一致，账号保持暂停"));
    }
    let endpoint = lease.endpoint()?;
    let shared = if let Some(proxy_id) = account["outboundProxyId"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        let members = rs_api.proxy_members(proxy_id).await?;
        if members.len() != 1
            || members
                .first()
                .is_none_or(|member| member["id"].as_str() != Some(account_id))
        {
            return Err(fault("RS 账号使用了共享代理，账号保持暂停"));
        }
        let users = rs_api
            .proxy_usage()
            .await?
            .iter()
            .filter(|(address, _)| {
                endpoint_host_port(address)
                    .is_some_and(|(host, port)| host == endpoint.bind_addr && port == endpoint.port)
            })
            .fold(0u64, |total, (_, accounts)| total.saturating_add(*accounts));
        users != 1
    } else {
        rs_api.accounts().await?.iter().any(|row| {
            row["id"].as_str() != Some(account_id) && account_uses_port(row, endpoint.port)
        })
    };
    if shared {
        return Err(fault("RS 中已有其他账号引用同一固定出口，账号保持暂停"));
    }
    Ok(())
}

pub(crate) async fn ipv6_check<PoolImpl: PoolApi, RsImpl: RsApi>(
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    body: Value,
) -> Result<Value, PluginFault> {
    let account_id = body["accountId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| fault("固定出口校验缺少账号标识"))?;
    let revision = body["credentialRevision"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(|| fault("固定出口校验缺少凭据版本"))?;
    let before = rs_api.detail(account_id).await?;
    validate_paused_export(&before, account_id, revision)?;
    let proxy_url = rs_api.exported_proxy(account_id).await?;
    let lookup_url = format!("{}/", proxy_url.trim_end_matches('/'));
    let mut lease = pool_api
        .lookup_endpoint(&lookup_url)
        .await?
        .ok_or_else(|| fault("账号固定代理不在代理池中，账号保持暂停"))?;
    let reference = consumer_ref(account_id);
    if lease.state == "reserved" {
        pool_api.probe(&lease.id).await?;
        lease = pool_api.activate(&lease.id, &reference).await?;
    }
    if lease.state != "active" || lease.consumer_ref.as_deref() != Some(reference.as_str()) {
        return Err(fault("固定代理归属不匹配，账号保持暂停"));
    }
    pool_api.probe(&lease.id).await?;
    let after = rs_api.detail(account_id).await?;
    validate_paused_export(&after, account_id, revision)?;
    Ok(json!({
        "accountId":account_id,
        "credentialRevision":revision,
        "independentIPv6":true,
    }))
}

pub(crate) async fn admin<RsImpl: RsApi>(
    rs_api: &RsImpl,
    path: &str,
    body: Value,
) -> Result<Value, PluginFault> {
    if !matches!(
        path,
        "/api/admin/accounts/batch-update" | "/api/admin/accounts/update"
    ) {
        return Err(fault("导入管理路径无效"));
    }
    rs_api.post(path, body).await
}

pub(crate) async fn cleanup_once<PoolImpl: PoolApi, RsImpl: RsApi>(
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    queue: &Queue,
    current_seconds: f64,
) -> Result<usize, PluginFault> {
    // 只处理作业已结束、且预留或最近一次续期已满 15 分钟的租约。未到期的直接跳过，
    // 这样平时一次清扫只有一次代理池查询，不读 RS 账号目录。
    let due: Vec<Lease> = pool_api
        .reserved()
        .await?
        .into_iter()
        .filter(|lease| {
            plugin_job_tag(lease)
                .is_some_and(|request_id| !job_is_active(queue, request_id, &lease.id))
                && lease.expires_at.is_some_and(|expires_at| {
                    expires_at - current_seconds <= CANCEL_REMAINING_SECONDS
                })
        })
        .collect();
    if due.is_empty() {
        return Ok(0);
    }
    let accounts = rs_api.accounts().await?;
    let mut changed = 0;
    for lease in due {
        if cleanup_lease(pool_api, rs_api, &accounts, &lease)
            .await
            .unwrap_or(false)
        {
            changed += 1;
        }
    }
    Ok(changed)
}

async fn cleanup_lease<PoolImpl: PoolApi, RsImpl: RsApi>(
    pool_api: &PoolImpl,
    rs_api: &RsImpl,
    accounts: &[Value],
    lease: &Lease,
) -> Result<bool, PluginFault> {
    let port = lease.endpoint()?.port;
    let matching: Vec<&Value> = accounts
        .iter()
        .filter(|row| account_uses_port(row, port))
        .collect();
    match matching.as_slice() {
        [account] => {
            let account_id = account["id"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| fault("RS 目录账号标识无效"))?;
            let proxy_url = rs_api.exported_proxy(account_id).await?;
            let lookup_url = format!("{}/", proxy_url.trim_end_matches('/'));
            let Some(found) = pool_api.lookup_endpoint(&lookup_url).await? else {
                return Ok(false);
            };
            if found.id != lease.id {
                return Ok(false);
            }
            pool_api.probe(&lease.id).await?;
            pool_api
                .activate(&lease.id, &consumer_ref(account_id))
                .await?;
            Ok(true)
        }
        [] => {
            pool_api.cancel(&lease.id, "plugin_job_finished").await?;
            Ok(true)
        }
        _ => Err(fault("多个 RS 账号引用同一固定出口，未自动绑定")),
    }
}

pub(crate) async fn cleanup_due(
    host: &crate::sdk::client::HostClient,
    budget: std::time::Duration,
) {
    // 维护周期剩余时间不够时直接跳过，不占用本分钟的清扫名额。
    if !pool::configured() || budget < CLEANUP_MIN_BUDGET {
        return;
    }
    let current = now();
    let mut previous = LAST_CLEANUP_MS.load(Ordering::Relaxed);
    loop {
        if current.saturating_sub(previous) < 60_000 {
            return;
        }
        match LAST_CLEANUP_MS.compare_exchange(
            previous,
            current,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed) => previous = observed,
        }
    }
    let Ok((queue, _)) = crate::host::load(host).await else {
        return;
    };
    let pool_api = pool::HostPool::new(host.clone());
    let rs_api = pool::HostRs::new(host.clone());
    // 探测是真实出口检查，单轮设上限；被截断的租约留给下一轮，各步操作本身是原子的。
    let limit = budget
        .saturating_sub(std::time::Duration::from_secs(5))
        .min(CLEANUP_MAX_RUN);
    let sweep = cleanup_once(&pool_api, &rs_api, &queue, current as f64 / 1000.0);
    if !matches!(tokio::time::timeout(limit, sweep).await, Ok(Ok(_))) {
        let _ = host
            .call(
                "host.log",
                json!({
                    "event": "fleet.reauth.import_cleanup_unfinished",
                    "level": "warn"
                }),
                vec![],
            )
            .await;
    }
}

fn valid_request_id(value: &str) -> bool {
    (8..=53).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

fn account_email_matches(account: &Value, email: &str) -> bool {
    account["email"]
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case(email))
}

fn renewal_key(lease: &Lease) -> String {
    lease
        .tags
        .iter()
        .find_map(|tag| tag.strip_prefix("plugin_job:"))
        .filter(|value| !value.is_empty())
        .map(|value| format!("plugin:complete:{value}"))
        .unwrap_or_else(|| format!("plugin:complete:{}", lease.id))
}

fn plugin_job_tag(lease: &Lease) -> Option<&str> {
    lease
        .tags
        .iter()
        .find_map(|tag| tag.strip_prefix("plugin_job:"))
        .filter(|value| !value.is_empty())
}

// 带 RT 的新号行不记录原生开始标识，所以同时按作业里保存的租约标识匹配。
fn job_is_active(queue: &Queue, request_id: &str, lease_id: &str) -> bool {
    queue.jobs_slice().iter().any(|job| {
        job.active()
            && (job.request_id == request_id
                || job.import_info.as_ref().is_some_and(|info| {
                    info.native_start_id.as_deref() == Some(request_id)
                        || info.lease_id.as_deref() == Some(lease_id)
                }))
    }) || queue.pending_imports.iter().any(|batch| {
        batch
            .items
            .iter()
            .any(|item| item.native_start_id.as_deref() == Some(request_id))
    })
}

fn account_uses_port(account: &Value, port: u16) -> bool {
    account["outboundProxyEndpoint"]
        .as_str()
        .and_then(endpoint_host_port)
        .is_some_and(|(_, account_port)| account_port == port)
}

pub(crate) fn account_uses_lease(account: &Value, lease: &Lease) -> bool {
    let Ok(endpoint) = lease.endpoint() else {
        return false;
    };
    account["outboundProxyEndpoint"]
        .as_str()
        .and_then(endpoint_host_port)
        .is_some_and(|(host, port)| host == endpoint.bind_addr && port == endpoint.port)
}

fn endpoint_host_port(value: &str) -> Option<(String, u16)> {
    if let Ok(parsed) = url::Url::parse(value) {
        return Some((
            parsed.host_str()?.trim_matches(['[', ']']).to_owned(),
            parsed.port()?,
        ));
    }
    let (host, port) = value.rsplit_once(':')?;
    Some((host.trim_matches(['[', ']']).to_owned(), port.parse().ok()?))
}

fn validate_paused_export(
    account: &Value,
    account_id: &str,
    revision: u64,
) -> Result<(), PluginFault> {
    if account["id"] != account_id
        || account["provider"] != "openai"
        || account["authenticationKind"] != "oauth"
        || account["enabled"] != false
        || account["capacity"]["usedSlots"].as_u64() != Some(0)
        || account["_credentialRevision"].as_u64() != Some(revision)
    {
        return Err(fault("账号未保持停用、空闲或凭据版本不符，固定出口未校验"));
    }
    Ok(())
}

fn unix_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
pub(crate) mod tests {
    use super::*;
    use crate::pool::{LeaseEndpoint, ReserveReply};
    use std::{
        cell::RefCell,
        collections::{BTreeMap, HashMap},
        rc::Rc,
    };

    struct PoolState {
        leases: BTreeMap<String, Lease>,
        request_keys: HashMap<String, String>,
        reserve_calls: usize,
        fail_probes: usize,
        cancelled: Vec<String>,
        lookup_id: Option<String>,
        next_id: usize,
    }

    #[derive(Clone)]
    pub(crate) struct FakePool {
        state: Rc<RefCell<PoolState>>,
    }

    impl FakePool {
        pub(crate) fn new(fail_probes: usize) -> Self {
            Self {
                state: Rc::new(RefCell::new(PoolState {
                    leases: BTreeMap::new(),
                    request_keys: HashMap::new(),
                    reserve_calls: 0,
                    fail_probes,
                    cancelled: Vec::new(),
                    lookup_id: None,
                    next_id: 1,
                })),
            }
        }

        pub(crate) fn add_reserved(&self, id: &str, port: u16, tags: &[&str]) {
            self.state.borrow_mut().leases.insert(
                id.to_owned(),
                Lease {
                    id: id.to_owned(),
                    state: "reserved".into(),
                    consumer_ref: None,
                    tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
                    expires_at: Some(4_000_000_000.0),
                    endpoint: Some(LeaseEndpoint {
                        bind_addr: "127.0.0.1".into(),
                        port,
                        username: Some("fixture-user".into()),
                        password: Some("fixture-pass".into()),
                    }),
                },
            );
        }

        pub(crate) fn lease(&self, id: &str) -> Lease {
            self.state.borrow().leases[id].clone()
        }

        pub(crate) fn reserved_count(&self) -> usize {
            self.state
                .borrow()
                .leases
                .values()
                .filter(|lease| lease.state == "reserved")
                .count()
        }

        pub(crate) fn reserve_count(&self) -> usize {
            self.state.borrow().reserve_calls
        }

        pub(crate) fn cancelled(&self) -> Vec<String> {
            self.state.borrow().cancelled.clone()
        }

        fn set_expires_at(&self, id: &str, expires_at: f64) {
            self.state
                .borrow_mut()
                .leases
                .get_mut(id)
                .unwrap()
                .expires_at = Some(expires_at);
        }

        fn set_lookup(&self, id: &str) {
            self.state.borrow_mut().lookup_id = Some(id.into());
        }
    }

    impl PoolApi for FakePool {
        async fn reserve(
            &self,
            request_key: &str,
            tags: &[String],
        ) -> Result<ReserveReply, PluginFault> {
            let mut state = self.state.borrow_mut();
            state.reserve_calls += 1;
            if let Some(id) = state.request_keys.get(request_key) {
                return Ok(ReserveReply {
                    replayed: true,
                    leases: vec![state.leases[id].clone()],
                });
            }
            let id = format!("ls_fixture_{}", state.next_id);
            state.next_id += 1;
            let lease = Lease {
                id: id.clone(),
                state: "reserved".into(),
                consumer_ref: None,
                tags: tags.to_vec(),
                expires_at: Some(4_000_000_000.0),
                endpoint: Some(LeaseEndpoint {
                    bind_addr: "127.0.0.1".into(),
                    port: 25000 + state.next_id as u16,
                    username: Some("fixture-user".into()),
                    password: Some("fixture-pass".into()),
                }),
            };
            state.request_keys.insert(request_key.into(), id.clone());
            state.leases.insert(id, lease.clone());
            Ok(ReserveReply {
                replayed: false,
                leases: vec![lease],
            })
        }

        async fn probe(&self, lease_id: &str) -> Result<Lease, PluginFault> {
            let mut state = self.state.borrow_mut();
            if state.fail_probes > 0 {
                state.fail_probes -= 1;
                return Err(fault("fixture probe failed"));
            }
            state
                .leases
                .get(lease_id)
                .cloned()
                .ok_or_else(|| fault("fixture lease missing"))
        }

        async fn activate(&self, lease_id: &str, consumer_ref: &str) -> Result<Lease, PluginFault> {
            let mut state = self.state.borrow_mut();
            let lease = state
                .leases
                .get_mut(lease_id)
                .ok_or_else(|| fault("fixture lease missing"))?;
            lease.state = "active".into();
            lease.consumer_ref = Some(consumer_ref.into());
            Ok(lease.clone())
        }

        async fn cancel(&self, lease_id: &str, _reason: &str) -> Result<(), PluginFault> {
            let mut state = self.state.borrow_mut();
            if let Some(lease) = state.leases.get_mut(lease_id) {
                lease.state = "released".into();
            }
            state.cancelled.push(lease_id.into());
            state
                .request_keys
                .retain(|_, mapped| mapped.as_str() != lease_id);
            Ok(())
        }

        async fn renew(&self, lease_id: &str, _progress_key: &str) -> Result<Lease, PluginFault> {
            Ok(self.lease(lease_id))
        }

        async fn get_lease(&self, lease_id: &str) -> Result<Lease, PluginFault> {
            Ok(self.lease(lease_id))
        }

        async fn lookup_endpoint(&self, _proxy_url: &str) -> Result<Option<Lease>, PluginFault> {
            let state = self.state.borrow();
            Ok(state
                .lookup_id
                .as_ref()
                .and_then(|id| state.leases.get(id))
                .cloned())
        }

        async fn reserved(&self) -> Result<Vec<Lease>, PluginFault> {
            Ok(self
                .state
                .borrow()
                .leases
                .values()
                .filter(|lease| lease.state == "reserved")
                .cloned()
                .collect())
        }
    }

    pub(crate) struct FakeRs {
        pub(crate) accounts: Vec<Value>,
        pub(crate) detail_account: Value,
        pub(crate) detail_fails: bool,
        pub(crate) start_fails: bool,
        pub(crate) complete_account: Option<String>,
        pub(crate) import_account: Option<String>,
        pub(crate) import_fails: bool,
        pub(crate) members: Vec<Value>,
        pub(crate) usage: Vec<(String, u64)>,
        pub(crate) directory_reads: std::cell::Cell<usize>,
        pub(crate) posts: RefCell<Vec<String>>,
        pub(crate) bodies: RefCell<Vec<Value>>,
    }

    impl FakeRs {
        pub(crate) fn new() -> Self {
            Self {
                accounts: Vec::new(),
                detail_account: Value::Null,
                detail_fails: false,
                start_fails: false,
                complete_account: None,
                import_account: None,
                import_fails: false,
                members: Vec::new(),
                usage: Vec::new(),
                directory_reads: std::cell::Cell::new(0),
                posts: RefCell::new(Vec::new()),
                bodies: RefCell::new(Vec::new()),
            }
        }
    }

    impl RsApi for FakeRs {
        async fn accounts_by_email(&self, email: &str) -> Result<Vec<Value>, PluginFault> {
            Ok(self
                .accounts
                .iter()
                .filter(|account| account_email_matches(account, email))
                .cloned()
                .collect())
        }

        async fn accounts(&self) -> Result<Vec<Value>, PluginFault> {
            self.directory_reads.set(self.directory_reads.get() + 1);
            Ok(self.accounts.clone())
        }

        async fn detail(&self, _account_id: &str) -> Result<Value, PluginFault> {
            if self.detail_fails {
                Err(fault("fixture detail failed"))
            } else {
                Ok(self.detail_account.clone())
            }
        }

        async fn exported_proxy(&self, _account_id: &str) -> Result<String, PluginFault> {
            Ok("http://fixture-user:fixture-pass@127.0.0.1:25001".into())
        }

        async fn proxy_members(&self, _proxy_id: &str) -> Result<Vec<Value>, PluginFault> {
            Ok(self.members.clone())
        }

        async fn proxy_usage(&self) -> Result<Vec<(String, u64)>, PluginFault> {
            Ok(self.usage.clone())
        }

        async fn post(&self, path: &str, body: Value) -> Result<Value, PluginFault> {
            self.posts.borrow_mut().push(path.into());
            self.bodies.borrow_mut().push(body);
            if path.ends_with("/oauth/start") && self.start_fails {
                return Err(fault("fixture start failed"));
            }
            if path.ends_with("/oauth/complete") {
                return Ok(json!({"accountId":self.complete_account}));
            }
            if path.ends_with("/accounts/import") {
                if self.import_fails {
                    return Err(fault("fixture import failed"));
                }
                return Ok(json!({"accountIds":[self.import_account]}));
            }
            Ok(
                json!({"flowId":"flow_fixture","authorizationUrl":"https://example.invalid/authorize"}),
            )
        }
    }

    #[tokio::test]
    async fn complete_keeps_binding_when_readback_fails() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_complete", 25001, &["plugin_job:complete"]);
        let mut rs_api = FakeRs::new();
        rs_api.complete_account = Some("acct_fixture".into());
        rs_api.detail_fails = true;
        let result = complete(
            &pool_api,
            &rs_api,
            json!({
                "provider":"openai",
                "flowId":"flow_fixture",
                "callbackUrl":"https://example.invalid/callback",
                "settings":{"enabled":true},
                "leaseId":"ls_complete",
            }),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(pool_api.lease("ls_complete").state, "active");
        assert!(pool_api.state.borrow().cancelled.is_empty());
    }

    fn complete_request() -> Value {
        json!({
            "provider":"openai",
            "flowId":"flow_fixture",
            "callbackUrl":"https://example.invalid/callback",
            "settings":{"enabled":true,"notes":"fixture"},
            "leaseId":"ls_complete",
        })
    }

    #[tokio::test]
    async fn complete_sends_a_paused_account_without_the_lease_id_and_binds_it() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_complete", 25001, &["plugin_job:complete"]);
        let mut rs_api = FakeRs::new();
        rs_api.complete_account = Some("acct_fixture".into());
        rs_api.detail_account = json!({"id":"acct_fixture","outboundProxyId":"proxy_fixture",
            "outboundProxyEndpoint":"http://127.0.0.1:25001/"});
        rs_api.members = vec![json!({"id":"acct_fixture"})];
        // 同一出口留有一条无人引用的旧记录，另一个出口有自己的账号：都不算共用。
        rs_api.usage = vec![
            ("http://127.0.0.1:25001/".into(), 1),
            ("http://127.0.0.1:25001".into(), 0),
            ("http://127.0.0.1:25002/".into(), 1),
        ];
        let result = complete(&pool_api, &rs_api, complete_request())
            .await
            .unwrap();
        assert_eq!(result["accountId"], "acct_fixture");
        // 有代理记录时独占检查不读账号目录。
        assert_eq!(rs_api.directory_reads.get(), 0);
        let bodies = rs_api.bodies.borrow();
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].get("leaseId").is_none());
        assert_eq!(bodies[0]["settings"]["enabled"], false);
        assert_eq!(bodies[0]["settings"]["notes"], "fixture");
        let lease = pool_api.lease("ls_complete");
        assert_eq!(lease.state, "active");
        assert_eq!(lease.consumer_ref.as_deref(), Some("1633d3e55cd38983"));
    }

    #[tokio::test]
    async fn complete_reports_a_port_referenced_by_another_account_without_cancelling() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_complete", 25001, &["plugin_job:complete"]);
        let mut rs_api = FakeRs::new();
        rs_api.complete_account = Some("acct_fixture".into());
        rs_api.detail_account =
            json!({"id":"acct_fixture","outboundProxyEndpoint":"http://127.0.0.1:25001/"});
        rs_api.accounts = vec![
            rs_api.detail_account.clone(),
            json!({"id":"acct_other","outboundProxyEndpoint":"http://127.0.0.1:25001"}),
        ];
        assert!(
            complete(&pool_api, &rs_api, complete_request())
                .await
                .is_err()
        );
        assert_eq!(pool_api.lease("ls_complete").state, "active");
        assert!(pool_api.state.borrow().cancelled.is_empty());
    }

    #[tokio::test]
    async fn complete_reports_an_exit_shared_through_a_second_proxy_record() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_complete", 25001, &["plugin_job:complete"]);
        let mut rs_api = FakeRs::new();
        rs_api.complete_account = Some("acct_fixture".into());
        rs_api.detail_account = json!({"id":"acct_fixture","outboundProxyId":"proxy_fixture",
            "outboundProxyEndpoint":"http://127.0.0.1:25001/"});
        rs_api.members = vec![json!({"id":"acct_fixture"})];
        rs_api.usage = vec![
            ("http://127.0.0.1:25001/".into(), 1),
            ("http://127.0.0.1:25001".into(), 1),
        ];
        assert!(
            complete(&pool_api, &rs_api, complete_request())
                .await
                .is_err()
        );
        assert_eq!(pool_api.lease("ls_complete").state, "active");
        assert!(pool_api.state.borrow().cancelled.is_empty());
    }

    #[tokio::test]
    async fn start_cancels_failed_rs_start_and_eight_probe_failures() {
        let pool_api = FakePool::new(0);
        let mut rs_api = FakeRs::new();
        rs_api.start_fails = true;
        let result = start(
            &pool_api,
            &rs_api,
            json!({"email":"fixture@example.invalid","requestId":"request_start_fail"}),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(pool_api.reserved_count(), 0);

        let pool_api = FakePool::new(8);
        let rs_api = FakeRs::new();
        let result = start(
            &pool_api,
            &rs_api,
            json!({"email":"fixture2@example.invalid","requestId":"request_probe_fail"}),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(pool_api.reserved_count(), 0);
    }

    #[tokio::test]
    async fn same_request_id_does_not_create_a_second_lease() {
        let pool_api = FakePool::new(0);
        let rs_api = FakeRs::new();
        let request = json!({
            "email":"fixture@example.invalid",
            "requestId":"request_replay",
        });
        start(&pool_api, &rs_api, request.clone()).await.unwrap();
        start(&pool_api, &rs_api, request).await.unwrap();
        assert_eq!(pool_api.state.borrow().reserve_calls, 2);
        assert_eq!(pool_api.state.borrow().leases.len(), 1);
        assert_eq!(pool_api.state.borrow().request_keys.len(), 1);
    }

    #[tokio::test]
    async fn cleanup_skips_active_jobs_binds_accounts_cancels_orphans_and_ignores_untagged() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_active", 25001, &["plugin_job:active"]);
        pool_api.add_reserved("ls_bind", 25002, &["plugin_job:bind"]);
        pool_api.add_reserved("ls_cancel", 25003, &["plugin_job:cancel"]);
        pool_api.add_reserved("ls_foreign", 25004, &["legacy_site:lac03"]);
        let mut rs_api = FakeRs::new();
        pool_api.set_lookup("ls_bind");
        rs_api.accounts = vec![json!({
            "id":"acct_bind",
            "provider":"openai",
            "outboundProxyEndpoint":"127.0.0.1:25002",
        })];
        let queue: Queue = serde_json::from_value(json!({
            "jobs":[{
                "requestId":"request-active",
                "accountId":"",
                "status":"running",
                "step":"running",
                "message":"",
                "importInfo":{
                    "line":1,
                    "email":"fixture@example.invalid",
                    "nativeStartId":"active"
                }
            }]
        }))
        .unwrap();
        cleanup_once(&pool_api, &rs_api, &queue, 4_000_000_000.0)
            .await
            .unwrap();
        assert_eq!(pool_api.lease("ls_active").state, "reserved");
        assert_eq!(pool_api.lease("ls_bind").state, "active");
        assert_eq!(pool_api.lease("ls_cancel").state, "released");
        assert_eq!(pool_api.lease("ls_foreign").state, "reserved");
    }

    #[tokio::test]
    async fn complete_rejects_a_reservation_that_stays_too_short_after_renewal() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_short", 25001, &["plugin_job:short"]);
        pool_api.set_expires_at("ls_short", unix_seconds() + 200.0);
        let rs_api = FakeRs::new();
        let result = complete(
            &pool_api,
            &rs_api,
            json!({
                "provider":"openai",
                "flowId":"flow_fixture",
                "callbackUrl":"https://example.invalid/callback",
                "settings":{"enabled":true},
                "leaseId":"ls_short",
            }),
        )
        .await;
        assert!(result.is_err());
        assert!(rs_api.posts.borrow().is_empty());
    }

    #[tokio::test]
    async fn cleanup_cancels_only_orphans_past_the_age_threshold() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_fresh", 25010, &["plugin_job:fresh"]);
        pool_api.add_reserved("ls_mature", 25011, &["plugin_job:mature"]);
        let current_seconds = 1_000_000.0;
        pool_api.set_expires_at("ls_fresh", current_seconds + 1000.0);
        pool_api.set_expires_at("ls_mature", current_seconds + 800.0);
        let rs_api = FakeRs::new();
        let queue = Queue::default();
        cleanup_once(&pool_api, &rs_api, &queue, current_seconds)
            .await
            .unwrap();
        assert_eq!(pool_api.lease("ls_fresh").state, "reserved");
        assert_eq!(pool_api.lease("ls_mature").state, "released");
    }

    #[tokio::test]
    async fn cleanup_reads_the_account_directory_only_when_a_reservation_is_due() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_fresh", 25010, &["plugin_job:fresh"]);
        let current_seconds = 1_000_000.0;
        pool_api.set_expires_at("ls_fresh", current_seconds + 1000.0);
        let rs_api = FakeRs::new();
        let queue = Queue::default();
        assert_eq!(
            cleanup_once(&pool_api, &rs_api, &queue, current_seconds)
                .await
                .unwrap(),
            0
        );
        assert_eq!(rs_api.directory_reads.get(), 0);
        cleanup_once(&pool_api, &rs_api, &queue, current_seconds + 200.0)
            .await
            .unwrap();
        assert_eq!(rs_api.directory_reads.get(), 1);
        assert_eq!(pool_api.lease("ls_fresh").state, "released");
    }

    #[tokio::test]
    async fn cleanup_skips_a_running_job_known_only_by_its_lease() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_rt_line", 25020, &["plugin_job:nonce-of-an-rt-line"]);
        let rs_api = FakeRs::new();
        let queue: Queue = serde_json::from_value(json!({
            "jobs":[{
                "requestId":"batch:1",
                "accountId":"",
                "status":"running",
                "step":"running",
                "message":"",
                "importInfo":{"line":1,"email":"fixture@example.invalid","leaseId":"ls_rt_line"}
            }]
        }))
        .unwrap();
        cleanup_once(&pool_api, &rs_api, &queue, 4_000_000_000.0)
            .await
            .unwrap();
        assert_eq!(pool_api.lease("ls_rt_line").state, "reserved");
        assert_eq!(rs_api.directory_reads.get(), 0);
    }

    #[tokio::test]
    async fn cleanup_does_not_bind_or_cancel_when_lookup_points_to_another_lease() {
        let pool_api = FakePool::new(0);
        pool_api.add_reserved("ls_bind", 25002, &["plugin_job:bind"]);
        pool_api.add_reserved("ls_other", 25099, &[]);
        pool_api.set_lookup("ls_other");
        let mut rs_api = FakeRs::new();
        rs_api.accounts = vec![json!({
            "id":"acct_bind",
            "provider":"openai",
            "outboundProxyEndpoint":"127.0.0.1:25002",
        })];
        let queue = Queue::default();
        cleanup_once(&pool_api, &rs_api, &queue, 4_000_000_000.0)
            .await
            .unwrap();
        assert_eq!(pool_api.lease("ls_bind").state, "reserved");
        assert!(
            !pool_api
                .state
                .borrow()
                .cancelled
                .iter()
                .any(|id| id == "ls_bind")
        );
    }

    #[tokio::test]
    async fn cleanup_continues_after_one_lease_probe_fails() {
        let pool_api = FakePool::new(1);
        pool_api.add_reserved("ls_first", 25002, &["plugin_job:first"]);
        pool_api.add_reserved("ls_second", 25003, &["plugin_job:second"]);
        pool_api.set_lookup("ls_first");
        let mut rs_api = FakeRs::new();
        rs_api.accounts = vec![json!({
            "id":"acct_bind",
            "provider":"openai",
            "outboundProxyEndpoint":"127.0.0.1:25002",
        })];
        let queue = Queue::default();
        cleanup_once(&pool_api, &rs_api, &queue, 4_000_000_000.0)
            .await
            .unwrap();
        assert_eq!(pool_api.lease("ls_first").state, "reserved");
        assert_eq!(pool_api.lease("ls_second").state, "released");
    }

    #[test]
    fn proxy_url_and_consumer_ref_match_the_frozen_contract() {
        let lease = Lease {
            id: "ls_fixture".into(),
            state: "reserved".into(),
            consumer_ref: None,
            tags: Vec::new(),
            expires_at: None,
            endpoint: Some(LeaseEndpoint {
                bind_addr: "127.0.0.1".into(),
                port: 25001,
                username: Some("user name+%:/@".into()),
                password: Some("p@ss:word/%?".into()),
            }),
        };
        assert_eq!(
            pool::proxy_url(&lease).unwrap(),
            "http://user%20name%2B%25%3A%2F%40:p%40ss%3Aword%2F%25%3F@127.0.0.1:25001"
        );
        assert_eq!(consumer_ref("acct_fixture"), "1633d3e55cd38983");
    }
}
