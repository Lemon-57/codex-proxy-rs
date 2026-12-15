//! PoolD 原生接口与 RS 管理接口的最小抽象
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]
use crate::host::{fault, query};
use crate::sdk::{PluginFault, call::host::HttpRequest, client::HostClient};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::RwLock;

const POOL_RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
// RS 代理目录单页上限是 200；500 页足够覆盖十万条记录。
const PROXY_PAGE_SIZE: &str = "200";
const PROXY_PAGE_LIMIT: u32 = 500;
// 新建网关账号导入需要把容量耗尽与其他代理池故障分开；消息只在进程内用于分类，不直接展示给调用方。
pub(crate) const CAPACITY_EXHAUSTED_MESSAGE: &str = "代理池没有可用固定出口，账号保持暂停";
const QUOTE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Clone)]
struct PoolConfig {
    base: String,
    token: String,
}

static CONFIG: RwLock<Option<PoolConfig>> = RwLock::new(None);

fn current_config() -> Option<PoolConfig> {
    match CONFIG.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn store_config(value: Option<PoolConfig>) {
    match CONFIG.write() {
        Ok(mut guard) => *guard = value,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = value;
        }
    }
}

pub(crate) fn configure(settings: &Value) -> bool {
    let Some(base) = settings["poolUrl"].as_str().map(str::trim) else {
        store_config(None);
        return false;
    };
    let Some(token) = settings["poolToken"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        store_config(None);
        return false;
    };
    if validate_base(base).is_err() {
        store_config(None);
        return false;
    }
    store_config(Some(PoolConfig {
        base: base.trim_end_matches('/').to_owned(),
        token: token.to_owned(),
    }));
    true
}

pub(crate) fn configured() -> bool {
    current_config().is_some()
}

pub(crate) fn validate_base(base: &str) -> Result<(), ()> {
    let url = url::Url::parse(base).map_err(|_| ())?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(());
    }
    Ok(())
}

#[derive(Clone, Deserialize)]
pub(crate) struct LeaseEndpoint {
    #[serde(default)]
    pub(crate) bind_addr: String,
    pub(crate) port: u16,
    #[serde(default)]
    pub(crate) username: Option<String>,
    #[serde(default)]
    pub(crate) password: Option<String>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Lease {
    pub(crate) id: String,
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) consumer_ref: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    #[serde(default)]
    pub(crate) expires_at: Option<f64>,
    pub(crate) endpoint: Option<LeaseEndpoint>,
}

impl Lease {
    pub(crate) fn endpoint(&self) -> Result<&LeaseEndpoint, PluginFault> {
        self.endpoint
            .as_ref()
            .ok_or_else(|| fault("代理池回执缺少固定出口，账号保持暂停"))
    }

    pub(crate) fn has_credentials(&self) -> bool {
        self.endpoint.as_ref().is_some_and(|endpoint| {
            endpoint
                .username
                .as_deref()
                .is_some_and(|value| !value.is_empty())
                && endpoint
                    .password
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct ReserveReply {
    #[serde(default)]
    pub(crate) replayed: bool,
    pub(crate) leases: Vec<Lease>,
}

#[allow(async_fn_in_trait)]
pub(crate) trait PoolApi {
    async fn reserve(
        &self,
        request_key: &str,
        tags: &[String],
    ) -> Result<ReserveReply, PluginFault>;
    async fn probe(&self, lease_id: &str) -> Result<Lease, PluginFault>;
    async fn activate(&self, lease_id: &str, consumer_ref: &str) -> Result<Lease, PluginFault>;
    async fn cancel(&self, lease_id: &str, reason: &str) -> Result<(), PluginFault>;
    async fn renew(&self, lease_id: &str, progress_key: &str) -> Result<Lease, PluginFault>;
    async fn get_lease(&self, lease_id: &str) -> Result<Lease, PluginFault>;
    async fn lookup_endpoint(&self, proxy_url: &str) -> Result<Option<Lease>, PluginFault>;
    async fn reserved(&self) -> Result<Vec<Lease>, PluginFault>;
}

#[allow(async_fn_in_trait)]
pub(crate) trait RsApi {
    async fn accounts_by_email(&self, email: &str) -> Result<Vec<Value>, PluginFault>;
    async fn accounts(&self) -> Result<Vec<Value>, PluginFault>;
    async fn detail(&self, account_id: &str) -> Result<Value, PluginFault>;
    async fn exported_proxy(&self, account_id: &str) -> Result<String, PluginFault>;
    async fn proxy_members(&self, proxy_id: &str) -> Result<Vec<Value>, PluginFault>;
    /// 全部代理记录的（出口地址，引用账号数）。同一出口可以有多条记录，调用方按出口汇总。
    async fn proxy_usage(&self) -> Result<Vec<(String, u64)>, PluginFault>;
    async fn post(&self, path: &str, body: Value) -> Result<Value, PluginFault>;
}

#[derive(Clone)]
pub(crate) struct HostPool {
    host: HostClient,
}

impl HostPool {
    pub(crate) fn new(host: HostClient) -> Self {
        Self { host }
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, PluginFault> {
        let config = current_config().ok_or_else(|| fault("请先在插件配置中填写代理池入口"))?;
        let mut headers = vec![
            (
                "authorization".into(),
                format!("Bearer {}", config.token).into_bytes(),
            ),
            ("x-pool-consumer".into(), b"rs".to_vec()),
            ("cache-control".into(), b"no-store".to_vec()),
        ];
        let payload = match body {
            Some(value) => {
                headers.push(("content-type".into(), b"application/json".to_vec()));
                serde_json::to_vec(&value).map_err(|_| fault("代理池请求编码失败"))?
            }
            None => Vec::new(),
        };
        let reply = self
            .host
            .http(
                HttpRequest {
                    method: method.into(),
                    url: format!("{}{}", config.base, path),
                    headers,
                },
                payload,
            )
            .await
            .map_err(|_| fault("代理池请求结果未确认，账号保持暂停"))?;
        let status = reply.status;
        let raw = reply
            .body
            .collect(POOL_RESPONSE_LIMIT)
            .await
            .map_err(|_| fault("代理池回执读取失败，账号保持暂停"))?;
        let value: Value =
            serde_json::from_slice(&raw).map_err(|_| fault("代理池回执格式无效，账号保持暂停"))?;
        if !(200..300).contains(&status) {
            return Err(pool_http_fault(status, &value));
        }
        Ok(value)
    }
}

impl PoolApi for HostPool {
    async fn reserve(
        &self,
        request_key: &str,
        tags: &[String],
    ) -> Result<ReserveReply, PluginFault> {
        let value = self
            .request(
                "POST",
                "/v1/leases",
                Some(json!({
                    "role":"primary",
                    "count":1,
                    "minCount":1,
                    "requestKey":request_key,
                    "tags":tags,
                })),
            )
            .await?;
        serde_json::from_value(value).map_err(|_| fault("代理池预留回执格式无效，账号保持暂停"))
    }

    async fn probe(&self, lease_id: &str) -> Result<Lease, PluginFault> {
        let path = format!(
            "/v1/leases/{}/probe",
            utf8_percent_encode(lease_id, QUOTE_SET)
        );
        let value = self.request("POST", &path, Some(json!({}))).await?;
        lease_from_field(value, "lease")
    }

    async fn activate(&self, lease_id: &str, consumer_ref: &str) -> Result<Lease, PluginFault> {
        let path = format!(
            "/v1/leases/{}/activate",
            utf8_percent_encode(lease_id, QUOTE_SET)
        );
        let value = self
            .request(
                "POST",
                &path,
                Some(json!({
                    "consumerRef":consumer_ref,
                    "retainExisting":true,
                    "previousConsumerRefs":[consumer_ref],
                })),
            )
            .await?;
        lease_from_field(value, "lease")
    }

    async fn cancel(&self, lease_id: &str, reason: &str) -> Result<(), PluginFault> {
        let path = format!("/v1/leases/{}", utf8_percent_encode(lease_id, QUOTE_SET));
        self.request("DELETE", &path, Some(json!({"reason":reason})))
            .await
            .map(|_| ())
    }

    async fn renew(&self, lease_id: &str, progress_key: &str) -> Result<Lease, PluginFault> {
        let path = format!(
            "/v1/leases/{}/renew",
            utf8_percent_encode(lease_id, QUOTE_SET)
        );
        let value = self
            .request(
                "POST",
                &path,
                Some(json!({"progressKey":progress_key,"seconds":1800})),
            )
            .await?;
        lease_from_field(value, "lease")
    }

    async fn get_lease(&self, lease_id: &str) -> Result<Lease, PluginFault> {
        let path = format!(
            "/v1/leases/{}?includeSecrets=1",
            utf8_percent_encode(lease_id, QUOTE_SET)
        );
        let value = self.request("GET", &path, None).await?;
        lease_from_field(value, "lease")
    }

    async fn lookup_endpoint(&self, proxy_url: &str) -> Result<Option<Lease>, PluginFault> {
        let value = self
            .request(
                "POST",
                "/v1/endpoints/lookup",
                Some(json!({"url":proxy_url})),
            )
            .await?;
        match value.get("lease") {
            Some(Value::Null) | None => Ok(None),
            Some(_) => serde_json::from_value(value["lease"].clone())
                .map(Some)
                .map_err(|_| fault("代理池出口回执格式无效，账号保持暂停")),
        }
    }

    async fn reserved(&self) -> Result<Vec<Lease>, PluginFault> {
        let mut result = Vec::new();
        let mut after = String::new();
        for _ in 0..100 {
            let path = format!(
                "/v1/leases?state=reserved&role=primary&after={}&limit=500&includeSecrets=0",
                utf8_percent_encode(&after, QUOTE_SET)
            );
            let value = self.request("GET", &path, None).await?;
            let mut page: Vec<Lease> = serde_json::from_value(
                value
                    .get("leases")
                    .cloned()
                    .ok_or_else(|| fault("代理池预留列表格式无效"))?,
            )
            .map_err(|_| fault("代理池预留列表格式无效"))?;
            let short = page.len() < 500;
            if let Some(last) = page.last() {
                after = last.id.clone();
            }
            result.append(&mut page);
            if short {
                return Ok(result);
            }
        }
        Err(fault("代理池预留列表超过本次读取上限"))
    }
}

fn pool_http_fault(status: u16, value: &Value) -> PluginFault {
    let message = match (status, value["error"].as_str()) {
        (400, _) => "代理池拒绝了请求，账号保持暂停",
        (403, _) => "代理池鉴权失败，请核对插件配置",
        (409, _) => "代理池存在冲突或未完成流程，账号保持暂停",
        (503, Some("capacity_exhausted")) => CAPACITY_EXHAUSTED_MESSAGE,
        (503, _) => "代理池暂不可用，账号保持暂停",
        _ => "代理池请求失败，账号保持暂停",
    };
    fault(message)
}

fn lease_from_field(mut value: Value, field: &str) -> Result<Lease, PluginFault> {
    let lease = value
        .get_mut(field)
        .map(Value::take)
        .ok_or_else(|| fault("代理池回执缺少租约，账号保持暂停"))?;
    serde_json::from_value(lease).map_err(|_| fault("代理池租约格式无效，账号保持暂停"))
}

#[derive(Clone)]
pub(crate) struct HostRs {
    host: HostClient,
}

impl HostRs {
    pub(crate) fn new(host: HostClient) -> Self {
        Self { host }
    }
}

impl RsApi for HostRs {
    async fn accounts_by_email(&self, email: &str) -> Result<Vec<Value>, PluginFault> {
        crate::accounts_by_email(&self.host, email).await
    }

    async fn accounts(&self) -> Result<Vec<Value>, PluginFault> {
        crate::directory_uncached(&self.host).await
    }

    async fn detail(&self, account_id: &str) -> Result<Value, PluginFault> {
        crate::detail(&self.host, account_id).await
    }

    async fn exported_proxy(&self, account_id: &str) -> Result<String, PluginFault> {
        let account = crate::detail(&self.host, account_id).await?;
        crate::proxy(&self.host, &account).await
    }

    async fn proxy_members(&self, proxy_id: &str) -> Result<Vec<Value>, PluginFault> {
        let path = query(
            "/api/admin/proxies/accounts",
            &[("proxyId", proxy_id), ("page", "1"), ("pageSize", "100")],
        );
        let data = crate::host::admin(&self.host, "GET", &path, None).await?;
        data["items"]
            .as_array()
            .cloned()
            .ok_or_else(|| fault("代理成员列表格式无效"))
    }

    async fn proxy_usage(&self) -> Result<Vec<(String, u64)>, PluginFault> {
        // 其他入口可能同时增删代理记录；读到不一致的快照就整份重读，最多三次。
        for _ in 0..3 {
            if let Some(usage) = self.proxy_usage_snapshot().await? {
                return Ok(usage);
            }
        }
        Err(fault("代理目录在读取期间持续变化，未确认固定出口独占"))
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, PluginFault> {
        crate::host::admin(&self.host, "POST", path, Some(body)).await
    }
}

impl HostRs {
    /// 读取一份完整的代理目录；分页期间总数变化或出现重复记录时返回 `None`，由调用方重读。
    /// 代理目录每页约 30 毫秒，比账号目录快一个数量级，所以独占检查走这里。
    async fn proxy_usage_snapshot(&self) -> Result<Option<Vec<(String, u64)>>, PluginFault> {
        let mut usage = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut expected_total = None;
        for page in 1..=PROXY_PAGE_LIMIT {
            let page_text = page.to_string();
            let path = query(
                "/api/admin/proxies",
                &[("page", page_text.as_str()), ("pageSize", PROXY_PAGE_SIZE)],
            );
            let data = crate::host::admin(&self.host, "GET", &path, None).await?;
            let total = data["page"]["total"]
                .as_u64()
                .ok_or_else(|| fault("代理目录分页信息无效"))?;
            if expected_total.is_some_and(|expected| expected != total) {
                return Ok(None);
            }
            expected_total = Some(total);
            let items = data["items"]
                .as_array()
                .ok_or_else(|| fault("代理目录格式无效"))?;
            for item in items {
                let id = item["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| fault("代理目录记录标识无效"))?;
                if !seen.insert(id.to_owned()) {
                    return Ok(None);
                }
                // 没有出口地址的记录不可能指向固定出口，跳过；引用计数读不出来时按
                // 「有人引用」处理，只有它正好落在被检查的出口上才会让独占检查失败。
                if let Some(endpoint) = item["endpoint"].as_str() {
                    let accounts = item["accountCount"].as_u64().unwrap_or(u64::MAX);
                    usage.push((endpoint.to_owned(), accounts));
                }
            }
            if seen.len() as u64 == total {
                return Ok(Some(usage));
            }
            if items.is_empty() {
                return Ok(None);
            }
        }
        Err(fault("代理目录超过本次读取上限"))
    }
}

pub(crate) fn proxy_url(lease: &Lease) -> Result<String, PluginFault> {
    let endpoint = lease.endpoint()?;
    let username = endpoint
        .username
        .as_deref()
        .ok_or_else(|| fault("代理池租约缺少认证，账号保持暂停"))?;
    let password = endpoint
        .password
        .as_deref()
        .ok_or_else(|| fault("代理池租约缺少认证，账号保持暂停"))?;
    let host = if endpoint.bind_addr.contains(':') && !endpoint.bind_addr.starts_with('[') {
        format!("[{}]", endpoint.bind_addr)
    } else {
        endpoint.bind_addr.clone()
    };
    Ok(format!(
        "http://{}:{}@{}:{}",
        utf8_percent_encode(username, QUOTE_SET),
        utf8_percent_encode(password, QUOTE_SET),
        host,
        endpoint.port
    ))
}

pub(crate) fn consumer_ref(account_id: &str) -> String {
    let digest = Sha256::digest(account_id.as_bytes());
    let mut output = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}
