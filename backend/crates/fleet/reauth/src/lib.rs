//! 账号重新授权、新增账号导入与 Team 空间新建网关账号；原重新授权插件在网关进程内的库实现
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice
)]

mod automatic;
mod control;
mod deletion;
mod diagnostics;
mod enablement;
mod executor;
mod grouping;
mod host;
mod import_profile;
mod json;
mod manager;
mod native;
mod native_import;
mod nomination;
mod onboarding;
mod plans;
mod pool;
mod push;
mod recovery;
pub mod sdk;
mod sessions;
mod summary;
mod team;
mod verification;
mod worker;

pub(crate) use host::admin;
pub(crate) use manager::{
    DirectoryCache, ImportInfo, Job, Manager, PendingImportBatch, PendingImportItem, Queue,
    account_detail_optional, account_email_matches, accounts_by_email, detail, directory_uncached,
    eligible, import_notes_valid, import_proxy_valid, notes_valid, proxy, queue_payload,
    require_idle, settings, totp_valid,
};

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use gateway_fleet_kit::{Fault, FleetHost, ProtocolRunner, RsPusher, fault};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::sdk::{
    ErrorCode,
    call::management::ManagementRequest,
    client::{CallContext, HostClient, TypedCall},
};

const MANAGEMENT_TIMEOUT_MS: u64 = 120_000;

/// 重新授权与导入服务；一个网关进程只构造一个
pub struct ReauthService {
    manager: Arc<Mutex<Manager>>,
    client: HostClient,
    directory_cache: DirectoryCache,
    runtime: worker::Runtime,
    executor: Arc<executor::Executor>,
    controls: Arc<Mutex<()>>,
    worker_notify: Arc<tokio::sync::Notify>,
    wake_requested: Arc<std::sync::atomic::AtomicBool>,
    automatic_scan_reset: Arc<std::sync::atomic::AtomicBool>,
    default_concurrency: std::sync::atomic::AtomicUsize,
}

impl ReauthService {
    /// `configuration` 的字段与原插件配置同名：`poolUrl`、`poolToken`、`mailshopRtApiKey`、
    /// `mailshopRtEmails`、`mailcomKey`、`concurrency`
    #[must_use]
    pub fn new(host: Arc<dyn FleetHost>, configuration: Value) -> Arc<Self> {
        let client = HostClient::new(Arc::clone(&host));
        let directory_cache = DirectoryCache::new();
        let automatic_scan_reset = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let default_concurrency = control::normalize_concurrency(
            configuration.get("concurrency").and_then(Value::as_u64),
        );
        pool::configure(&configuration);
        let worker_notify = Arc::new(tokio::sync::Notify::new());
        let wake_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runtime = worker::Runtime::new(host.data_dir());
        let manager = Manager {
            imports: std::collections::VecDeque::new(),
            pool_url: configuration
                .get("poolUrl")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            mailshop_rt_api_key: configuration
                .get("mailshopRtApiKey")
                .and_then(Value::as_str)
                .map(str::to_owned),
            mailshop_rt_emails: mailshop_emails(&configuration),
            mailcom_key: configuration
                .get("mailcomKey")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            runtime: runtime.clone(),
            workers: Vec::new(),
            default_concurrency,
            worker_notify: Arc::clone(&worker_notify),
            wake_requested: Arc::clone(&wake_requested),
            drain_until: None,
            recovered: false,
            next_refresh_group_check: None,
            directory_cache: directory_cache.clone(),
            automatic_scan_at: None,
            automatic_scan_backlog: false,
            had_active_jobs: None,
            automatic_scan_reset: Arc::clone(&automatic_scan_reset),
        };
        Arc::new(Self {
            manager: Arc::new(Mutex::new(manager)),
            client,
            directory_cache,
            runtime,
            executor: executor::Executor::new(),
            controls: Arc::new(Mutex::new(())),
            worker_notify,
            wake_requested,
            automatic_scan_reset,
            default_concurrency: std::sync::atomic::AtomicUsize::new(default_concurrency),
        })
    }

    /// 配置保存后立即生效；字段含义同 `new`
    pub async fn reconfigure(&self, configuration: Value) {
        pool::configure(&configuration);
        let default_concurrency = control::normalize_concurrency(
            configuration.get("concurrency").and_then(Value::as_u64),
        );
        self.default_concurrency
            .store(default_concurrency, std::sync::atomic::Ordering::SeqCst);
        let mut manager = self.manager.lock().await;
        manager.pool_url = configuration
            .get("poolUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        manager.mailshop_rt_api_key = configuration
            .get("mailshopRtApiKey")
            .and_then(Value::as_str)
            .map(str::to_owned);
        manager.mailshop_rt_emails = mailshop_emails(&configuration);
        manager.mailcom_key = configuration
            .get("mailcomKey")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        manager.default_concurrency = default_concurrency;
    }

    /// 管理请求入口；`path` 形如 `api/jobs`，`query` 不含 `?`
    pub async fn management(
        &self,
        method: &str,
        path: &str,
        query: &str,
        payload: Vec<u8>,
    ) -> Result<Value, Fault> {
        Box::pin(self.management_inner(method, path, query, payload)).await
    }

    async fn management_inner(
        &self,
        method: &str,
        path: &str,
        query: &str,
        payload: Vec<u8>,
    ) -> Result<Value, Fault> {
        let client = self
            .client
            .with_budget(Duration::from_millis(MANAGEMENT_TIMEOUT_MS));
        let call = TypedCall {
            request: ManagementRequest {
                method: method.to_owned(),
                path: path.to_owned(),
                query: query.to_owned(),
                content_type: Some("application/json".into()),
                headers: vec![],
            },
            payload,
            context: CallContext {
                timeout_ms: MANAGEMENT_TIMEOUT_MS,
            },
            host: client,
        };
        let default_concurrency = self
            .default_concurrency
            .load(std::sync::atomic::Ordering::SeqCst);
        if call.request.path == "api/accounts"
            && call.request.method == "GET"
            && call.payload.is_empty()
            && call.request.query.is_empty()
        {
            manager::rows(call.host.clone(), false).await
        } else if call.request.path == "api/accounts-errors"
            && call.request.method == "GET"
            && call.payload.is_empty()
            && call.request.query.is_empty()
        {
            manager::rows(call.host.clone(), true).await
        } else if call.request.path == "api/team-accounts"
            && call.request.method == "GET"
            && call.payload.is_empty()
            && call.request.query.is_empty()
        {
            self.directory_cache
                .get(&call.host)
                .await
                .map(|accounts| team::accounts(&accounts))
        } else if call.request.path == "api/team-members"
            && call.request.method == "POST"
            && call.request.query.is_empty()
        {
            team::members(&call.host, &call.payload).await
        } else if call.request.path == "api/team-member-remove"
            && call.request.method == "POST"
            && call.request.query.is_empty()
        {
            team::remove_member(&call.host, &call.payload).await
        } else if call.request.path == "api/tick" {
            if call.request.method == "POST"
                && call.payload == b"{}"
                && call.request.query.is_empty()
            {
                Ok(json!({"ok": true, "background": true}))
            } else {
                Err(fault("请求格式无效"))
            }
        } else if call.request.path == "api/executor"
            && call.request.method == "GET"
            && call.payload.is_empty()
            && call.request.query.is_empty()
        {
            self.executor.status(&call.host).await
        } else if call.request.path == "api/automation"
            || call.request.path == "api/concurrency"
            || call.request.path == "api/jobs"
        {
            let _control = self.controls.lock().await;
            let automation = call.request.path == "api/automation";
            let concurrency = call.request.path == "api/concurrency";
            let reply = control::handle(call, default_concurrency).await;
            if automation {
                self.automatic_scan_reset
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if concurrency && reply.is_ok() {
                self.wake_requested
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.worker_notify.notify_one();
            }
            reply
        } else {
            let mut manager = self.manager.lock().await;
            if call.request.method == "GET" {
                manager::handle(&mut manager, call).await
            } else if call.request.path == "api/standby" && call.request.query.is_empty() {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct StandbyRequest {
                    #[serde(default)]
                    drain: bool,
                }
                let request: StandbyRequest =
                    serde_json::from_slice(&call.payload).map_err(|_| fault("待命参数无效"))?;
                if !manager.workers.is_empty() || !manager.imports.is_empty() {
                    if request.drain {
                        manager.drain_until =
                            Some(std::time::Instant::now() + Duration::from_secs(180));
                        manager
                            .wake_requested
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        manager.worker_notify.notify_one();
                        Err(fault(&format!(
                            "本宿主仍有 {} 个授权任务执行中，已停止启动新任务，等待当前任务自然完成",
                            manager.workers.len() + usize::from(!manager.imports.is_empty())
                        )))
                    } else {
                        Err(fault("本宿主仍有授权工作，不能交接执行权"))
                    }
                } else {
                    manager.drain_until = None;
                    self.executor.standby(&call.host).await
                }
            } else {
                let host = call.host.clone();
                let tick = call.request.path == "api/tick";
                let allow_idle_takeover = matches!(
                    call.request.path.as_str(),
                    "api/import-line" | "api/import" | "api/submit" | "api/enable"
                );
                let result = self
                    .executor
                    .run(
                        &host,
                        allow_idle_takeover,
                        manager::handle(&mut manager, call),
                    )
                    .await;
                if manager.workers.is_empty() && manager.imports.is_empty() {
                    // 不留空闲的 120 秒租约，避免当前正式入口看起来在另一宿主上。
                    let _ = self.executor.release(&host).await;
                }
                match result {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => {
                        manager.workers.clear();
                        manager.imports.clear();
                        manager.recovered = false;
                        if tick {
                            Ok(json!({"ok": true, "standby": true}))
                        } else {
                            Err(fault(
                                "授权由另一宿主处理，请从当前正式入口操作；状态仍可读取",
                            ))
                        }
                    }
                    Err(error) => {
                        if tick || error.code == ErrorCode::Conflict {
                            manager.workers.clear();
                            manager.imports.clear();
                            manager.recovered = false;
                        }
                        Err(error)
                    }
                }
            }
        }
    }

    /// 后台维护一轮；`budget_ms` 是本轮可用的总时长
    pub async fn reconcile(&self, budget_ms: u64) -> Result<(), Fault> {
        Box::pin(self.reconcile_inner(budget_ms)).await
    }

    /// 等到有新的工作信号：提交或取消了任务、调整了并发，或协议进程给出了终态
    /// 后台循环在两轮维护之间等它，不必等满固定间隔
    pub async fn work_signal(&self) {
        self.worker_notify.notified().await;
    }

    /// 让正在等工作信号的后台循环立即进入下一轮；后台开关变化时调用
    pub fn nudge(&self) {
        self.worker_notify.notify_one();
    }

    async fn reconcile_inner(&self, budget_ms: u64) -> Result<(), Fault> {
        let started = std::time::Instant::now();
        let client = self.client.with_budget(Duration::from_millis(budget_ms));
        let pump_stop = if budget_ms >= 30_000 {
            let margin_ms = (budget_ms / 3).clamp(10_000, 35_000);
            let run_ms = budget_ms.saturating_sub(margin_ms).min(80_000);
            Some(started + Duration::from_millis(run_ms))
        } else {
            None
        };
        let mut first_pass = true;
        let mut last_tick_at = started;
        loop {
            let should_continue = {
                let lock_result = if first_pass {
                    self.manager.try_lock().ok()
                } else {
                    tokio::time::timeout(Duration::from_millis(500), self.manager.lock())
                        .await
                        .ok()
                };
                let Some(mut guard) = lock_result else {
                    if first_pass {
                        return Ok(());
                    }
                    if pump_stop.is_some_and(|stop| std::time::Instant::now() < stop) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                    break;
                };
                let run_now = first_pass
                    || guard.needs_pump_tick()
                    || last_tick_at.elapsed() >= Duration::from_secs(12);
                first_pass = false;
                if run_now {
                    last_tick_at = std::time::Instant::now();
                    let result = self
                        .executor
                        .run(&client, false, guard.tick(&client, pump_stop))
                        .await;
                    if !matches!(&result, Ok(Some(()))) {
                        guard.workers.clear();
                        guard.imports.clear();
                        guard.recovered = false;
                    }
                    if guard.workers.is_empty() && guard.imports.is_empty() {
                        let _ = self.executor.release(&client).await;
                    }
                    result?;
                }
                !guard.workers.is_empty() || guard.automatic_scan_backlog
            };
            if !should_continue {
                break;
            }
            let Some(stop) = pump_stop else {
                break;
            };
            let now = std::time::Instant::now();
            if now >= stop {
                break;
            }
            let wait = (stop - now).min(Duration::from_secs(2));
            let _ = tokio::time::timeout(wait, self.worker_notify.notified()).await;
        }
        // 清扫挂在宿主维护周期上，页面没打开时也会执行；已让出执行权的旧进程不参与。
        if !self.executor.is_standby() {
            let budget = Duration::from_millis(budget_ms).saturating_sub(started.elapsed());
            native_import::cleanup_due(&client, budget).await;
        }
        Ok(())
    }

    /// 进程退出前回收协议子进程
    pub async fn shutdown(&self) {
        let mut manager = self.manager.lock().await;
        for mut worker in manager.workers.drain(..) {
            let _ = worker.child.kill().await;
        }
        let _ = manager.runtime.cleanup();
    }

    /// Team 检测确认 OAuth 失效后提交原生重新授权；`request` 为 `{"accounts": [{"accountId", "email"}]}`。
    /// 只为 RS 侧同样确认凭据失效的账号入队，每次异常只提交一次；结果形状见 `RsReauthorizer`
    pub async fn nominate(&self, request: Value) -> Result<Value, Fault> {
        let targets = nomination::parse(request)?;
        if targets.is_empty() {
            return Ok(json!({"inactive": false, "results": []}));
        }
        let client = self
            .client
            .with_budget(Duration::from_millis(MANAGEMENT_TIMEOUT_MS));
        let directory = self.directory_cache.clone();
        let mut manager = self.manager.lock().await;
        let result = self
            .executor
            .run(&client, true, async {
                manager.recover(&client).await?;
                nomination::submit(&client, &directory, &targets).await
            })
            .await;
        if manager.workers.is_empty() && manager.imports.is_empty() {
            let _ = self.executor.release(&client).await;
        }
        match result {
            Ok(Some((reply, submitted))) => {
                if submitted {
                    self.wake_requested
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.worker_notify.notify_one();
                }
                Ok(reply)
            }
            Ok(None) => {
                manager.workers.clear();
                manager.imports.clear();
                manager.recovered = false;
                Err(fault(
                    "授权由另一宿主处理，请从当前正式入口操作；状态仍可读取",
                ))
            }
            Err(error) => {
                if error.code == ErrorCode::Conflict {
                    manager.workers.clear();
                    manager.imports.clear();
                    manager.recovered = false;
                }
                Err(error)
            }
        }
    }

    /// 复用持久化队列供 Team 对账，包含尚未创建网关账号的导入失败
    pub async fn authorization_outcomes(
        &self,
    ) -> Result<Vec<gateway_fleet_kit::AuthorizationOutcome>, Fault> {
        let client = self
            .client
            .with_budget(Duration::from_millis(MANAGEMENT_TIMEOUT_MS));
        let (queue, _) = host::load(&client).await?;
        Ok(queue
            .jobs
            .iter()
            .filter_map(Job::authorization_outcome)
            .collect())
    }

    /// 按 `requestId` 读取任务状态；只读，不占用管理锁
    pub async fn job_states(&self, request_ids: &[String]) -> Result<Value, Fault> {
        let client = self
            .client
            .with_budget(Duration::from_millis(MANAGEMENT_TIMEOUT_MS));
        nomination::job_states(&client, request_ids).await
    }
}

fn mailshop_emails(configuration: &Value) -> Option<Vec<String>> {
    configuration
        .get("mailshopRtEmails")
        .and_then(Value::as_array)
        .map(|emails| {
            emails
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}

#[async_trait]
impl ProtocolRunner for ReauthService {
    async fn run(&self, input: Value, timeout: Duration) -> Result<Value, Fault> {
        self.runtime.run_once(input, timeout).await
    }
}

#[async_trait]
impl RsPusher for ReauthService {
    async fn push(&self, payload: Value) -> Result<Value, Fault> {
        let bytes = serde_json::to_vec(&payload).map_err(|_| fault("新建网关账号请求编码失败"))?;
        let client = self
            .client
            .with_budget(Duration::from_millis(MANAGEMENT_TIMEOUT_MS));
        let mut manager = self.manager.lock().await;
        let result = self
            .executor
            .run(&client, true, async {
                if bytes.len() > 65536 {
                    return Err(fault("插件请求参数无效"));
                }
                manager.recover(&client).await?;
                push::handle(&client, &bytes).await
            })
            .await;
        if manager.workers.is_empty() && manager.imports.is_empty() {
            let _ = self.executor.release(&client).await;
        }
        match result {
            Ok(Some(reply)) => {
                self.directory_cache.invalidate();
                Ok(reply)
            }
            Ok(None) => {
                manager.workers.clear();
                manager.imports.clear();
                manager.recovered = false;
                Err(fault(
                    "授权由另一宿主处理，请从当前正式入口操作；状态仍可读取",
                ))
            }
            Err(error) => {
                if error.code == ErrorCode::Conflict {
                    manager.workers.clear();
                    manager.imports.clear();
                    manager.recovered = false;
                }
                Err(error)
            }
        }
    }
}
