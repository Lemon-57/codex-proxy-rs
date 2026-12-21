//! 账号运维模块的组合入口：宿主适配、管理请求分派与后台循环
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

mod host;
mod service;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use gateway_admin::{
    model::AdminError,
    ports::{
        fleet::{FleetGateway, FleetStore},
        plugin_accounts::PluginAccountAccess,
    },
};
use gateway_fleet_kit::{Fault, FleetHost, ProtocolRunner, RsPusher, RsReauthorizer};
use gateway_fleet_reauth::ReauthService;
use gateway_fleet_team::TeamService;
use serde_json::{Map, Value, json};
use tokio::{sync::OnceCell, task::JoinHandle};

use host::NativeHost;
use service::FleetService;

const REAUTH_BUDGET_MS: u64 = 120_000;
const REAUTH_INTERVAL: Duration = Duration::from_secs(30);
const REAUTH_RETRY_DELAY: Duration = Duration::from_secs(5);
/// 被工作信号唤醒的那一轮可能正好撞上管理请求持有的锁而空转，隔这么久再补一轮
const REAUTH_FOLLOW_UP: Duration = Duration::from_secs(2);
const TEAM_TICK_INTERVAL: Duration = Duration::from_secs(30);
const ASSEMBLY_TIMEOUT: Duration = Duration::from_secs(20);
const BOOT_WINDOW_MS: i64 = 10 * 60 * 1000;
const BOOT_LIMIT: usize = 3;
const BOOT_KEEP: usize = 8;

/// 后台维护的激活开关；文档缺失、字段缺失或读取失败都按关闭处理
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Activation {
    pub(crate) reauth: bool,
    pub(crate) team: bool,
}

impl Activation {
    pub(crate) fn to_value(self) -> Value {
        json!({"reauth": self.reauth, "team": self.team})
    }
}

pub(crate) async fn read_activation(host: &dyn FleetHost) -> Activation {
    match host.doc_get("fleet.config", "activation").await {
        Ok(Some(doc)) => Activation {
            reauth: doc
                .value
                .get("reauth")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            team: doc
                .value
                .get("team")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        Ok(None) => Activation::default(),
        Err(_) => {
            tracing::warn!(
                target: "gateway_fleet",
                "激活开关读取失败，按关闭处理"
            );
            Activation::default()
        }
    }
}

/// 最近一次因频繁重启而自动关闭后台循环的时间；没有发生过时为 Null
pub(crate) async fn breaker_tripped_at(host: &dyn FleetHost) -> Value {
    match host.doc_get("fleet.config", "boots").await {
        Ok(Some(doc)) => doc.value.get("trippedAt").cloned().unwrap_or(Value::Null),
        Ok(None) | Err(_) => Value::Null,
    }
}

/// 记录本次进程启动，返回本进程是否允许运行后台循环。
/// 发布版遇到 panic 会直接终止整个网关进程；如果后台循环里有会反复触发的缺陷，
/// 网关会被拉起后再次拖垮。窗口内启动次数达到上限时关闭两个后台开关，把影响收敛为有限次数
async fn record_boot(host: &dyn FleetHost) -> bool {
    let now = chrono::Utc::now().timestamp_millis();
    let previous = match host.doc_get("fleet.config", "boots").await {
        Ok(Some(doc)) => doc.value,
        Ok(None) => Value::Null,
        Err(_) => {
            tracing::warn!(
                target: "gateway_fleet",
                "启动记录读取失败，本次不做频繁重启判断"
            );
            return true;
        }
    };
    let mut starts = previous
        .get("starts")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_i64)
                .filter(|at| *at <= now && now.saturating_sub(*at) < BOOT_WINDOW_MS)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    starts.push(now);
    let surplus = starts.len().saturating_sub(BOOT_KEEP);
    let starts = starts.into_iter().skip(surplus).collect::<Vec<_>>();
    let activation = read_activation(host).await;
    let tripped = starts.len() >= BOOT_LIMIT && (activation.reauth || activation.team);
    let mut record = Map::new();
    record.insert("starts".to_owned(), json!(starts));
    let tripped_at = if tripped {
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    } else {
        previous.get("trippedAt").cloned().unwrap_or(Value::Null)
    };
    record.insert("trippedAt".to_owned(), tripped_at);
    if host
        .doc_set("fleet.config", "boots", Value::Object(record))
        .await
        .is_err()
    {
        tracing::warn!(target: "gateway_fleet", "启动记录写入失败");
    }
    if !tripped {
        return true;
    }
    match host
        .doc_set(
            "fleet.config",
            "activation",
            Activation::default().to_value(),
        )
        .await
    {
        Ok(_) => {
            tracing::error!(
                target: "gateway_fleet",
                starts = starts.len(),
                "网关在 10 分钟内多次启动，已自动关闭账号运维的两个后台开关；确认原因后可在运维设置中重新开启"
            );
            true
        }
        Err(_) => {
            tracing::error!(
                target: "gateway_fleet",
                starts = starts.len(),
                "网关在 10 分钟内多次启动，后台开关关闭失败；本进程不再运行账号运维后台循环"
            );
            false
        }
    }
}

/// 装配运维模块并交给 `bind` 绑定到管理服务；任何一步失败或超时都只记录原因并返回 `None`。
/// 运维模块不属于数据面，装配失败不能阻止网关启动；未启用时管理接口返回 503
pub async fn assemble<B>(ports: Option<FleetPorts>, bind: B) -> Option<FleetBundle>
where
    B: FnOnce(Arc<dyn FleetGateway>) -> Result<(), AdminError>,
{
    let Some(ports) = ports else {
        tracing::error!(
            target: "gateway_fleet",
            "账号运维文档存储未装配，模块本次运行保持未启用"
        );
        return None;
    };
    let assembled = match tokio::time::timeout(ASSEMBLY_TIMEOUT, initialize(ports)).await {
        Ok(Ok(bundle)) => bind(bundle.gateway()).map(|()| bundle),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(AdminError::unavailable("账号运维模块装配超时")),
    };
    match assembled {
        Ok(bundle) => Some(bundle),
        Err(error) => {
            tracing::error!(
                target: "gateway_fleet",
                %error,
                "账号运维模块装配失败，本次运行保持未启用"
            );
            None
        }
    }
}

/// 组合根交给运维模块的全部外部能力
pub struct FleetPorts {
    pub store: Arc<dyn FleetStore>,
    pub accounts: Arc<dyn PluginAccountAccess>,
    pub providers: gateway_admin::ports::provider::ProviderAdminRegistry,
    /// 网关自身的内部 HTTP 分派器；模块内只保存 `Weak`
    pub dispatcher: Arc<dyn gateway_core::engine::middleware::http::Dispatcher>,
    pub http: Arc<gateway_host::outbound::HttpClient>,
    /// `<runtime_data_dir>/fleet`
    pub data_dir: PathBuf,
}

/// 已完成组装的运维模块
pub struct FleetBundle {
    gateway: Arc<dyn FleetGateway>,
    runtime: Runtime,
}

impl FleetBundle {
    #[must_use]
    pub fn gateway(&self) -> Arc<dyn FleetGateway> {
        Arc::clone(&self.gateway)
    }

    /// 启动后台循环；重复调用无效果
    pub fn start(&self) {
        self.runtime.start();
    }

    /// 停止后台循环并回收协议子进程
    pub async fn shutdown(&self) {
        self.runtime.shutdown().await;
    }
}

struct Runtime {
    host: Arc<dyn FleetHost>,
    reauth: Arc<ReauthService>,
    team: Arc<TeamService>,
    started: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Runtime {
    fn start(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::error!(
                target: "gateway_fleet",
                "后台循环启动失败：当前没有 Tokio 运行时"
            );
            return;
        }
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        // 两个循环共用一次启动记录的结论
        let gate = Arc::new(OnceCell::new());
        let reauth = Arc::clone(&self.reauth);
        let reauth_host = Arc::clone(&self.host);
        let reauth_gate = Arc::clone(&gate);
        let reauth_task = tokio::spawn(async move {
            reauth_loop(reauth, reauth_host, reauth_gate).await;
        });
        let team = Arc::clone(&self.team);
        let team_host = Arc::clone(&self.host);
        let team_task = tokio::spawn(async move {
            team_loop(team, team_host, gate).await;
        });
        tasks.push(reauth_task);
        tasks.push(team_task);
    }

    async fn shutdown(&self) {
        let handles = {
            let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *tasks)
        };
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
        self.reauth.shutdown().await;
    }
}

async fn loops_allowed(host: &dyn FleetHost, gate: &OnceCell<bool>) -> bool {
    *gate.get_or_init(|| record_boot(host)).await
}

async fn reauth_loop(
    reauth: Arc<ReauthService>,
    host: Arc<dyn FleetHost>,
    gate: Arc<OnceCell<bool>>,
) {
    if !loops_allowed(host.as_ref(), &gate).await {
        return;
    }
    // 启动后先让数据面稳定一个周期，再开始第一轮维护
    tokio::time::sleep(REAUTH_INTERVAL).await;
    let mut follow_up = false;
    loop {
        if read_activation(host.as_ref()).await.reauth {
            match reauth.reconcile(REAUTH_BUDGET_MS).await {
                Ok(()) => {
                    // 原插件宿主在账号变更时会立即触发下一轮维护；这里用模块自己的工作信号达到同样的效果，
                    // 否则任务结束后要等满一个间隔才收尾并开始下一个
                    let wait = if follow_up {
                        REAUTH_FOLLOW_UP
                    } else {
                        REAUTH_INTERVAL
                    };
                    follow_up = tokio::select! {
                        () = tokio::time::sleep(wait) => false,
                        () = reauth.work_signal() => true,
                    };
                }
                Err(error) => {
                    tracing::warn!(
                        target: "gateway_fleet",
                        code = ?error.code,
                        http_status = ?error.http_status,
                        send_state = ?error.send_state,
                        "重新授权维护失败，稍后重试"
                    );
                    follow_up = false;
                    tokio::time::sleep(REAUTH_RETRY_DELAY).await;
                }
            }
        } else {
            follow_up = false;
            tokio::select! {
                () = tokio::time::sleep(REAUTH_INTERVAL) => {}
                () = reauth.work_signal() => {}
            }
        }
    }
}

async fn team_loop(team: Arc<TeamService>, host: Arc<dyn FleetHost>, gate: Arc<OnceCell<bool>>) {
    if !loops_allowed(host.as_ref(), &gate).await {
        return;
    }
    loop {
        tokio::time::sleep(TEAM_TICK_INTERVAL).await;
        if read_activation(host.as_ref()).await.team {
            team.maintenance_tick().await;
        }
    }
}

/// Team 检测提交的重新授权同样受后台开关约束：开关关着时队列没有人推进，不入队
struct GatedReauth {
    host: Arc<dyn FleetHost>,
    reauth: Arc<ReauthService>,
}

#[async_trait]
impl RsReauthorizer for GatedReauth {
    async fn authorization_outcomes(
        &self,
    ) -> Result<Vec<gateway_fleet_kit::AuthorizationOutcome>, Fault> {
        self.reauth.authorization_outcomes().await
    }

    async fn reauthorize(&self, request: Value) -> Result<Value, Fault> {
        if !read_activation(self.host.as_ref()).await.reauth {
            return Ok(json!({"inactive": true, "results": []}));
        }
        self.reauth.nominate(request).await
    }

    async fn reauth_jobs(&self, request_ids: Vec<String>) -> Result<Value, Fault> {
        self.reauth.job_states(&request_ids).await
    }
}

/// 读取持久配置并组装全部服务；不启动后台循环
pub async fn initialize(ports: FleetPorts) -> Result<FleetBundle, AdminError> {
    let configuration = match ports.store.get("fleet.config", "reauth").await? {
        Some(record) if record.value.is_object() => record.value,
        Some(_) => Value::Object(Map::new()),
        None => Value::Object(Map::new()),
    };
    let host: Arc<dyn FleetHost> = Arc::new(NativeHost::new(
        Arc::clone(&ports.store),
        Arc::clone(&ports.accounts),
        ports.providers,
        Arc::downgrade(&ports.dispatcher),
        Arc::clone(&ports.http),
        ports.data_dir,
    ));
    let reauth = ReauthService::new(Arc::clone(&host), configuration);
    let runner: Arc<dyn ProtocolRunner> = Arc::clone(&reauth) as Arc<dyn ProtocolRunner>;
    let pusher: Arc<dyn RsPusher> = Arc::clone(&reauth) as Arc<dyn RsPusher>;
    let reauthorizer: Arc<dyn RsReauthorizer> = Arc::new(GatedReauth {
        host: Arc::clone(&host),
        reauth: Arc::clone(&reauth),
    });
    let team = TeamService::new(Arc::clone(&host), runner, pusher, reauthorizer);
    let service = FleetService::new(Arc::clone(&host), Arc::clone(&reauth), Arc::clone(&team));
    let gateway: Arc<dyn FleetGateway> = Arc::new(service);
    Ok(FleetBundle {
        gateway,
        runtime: Runtime {
            host,
            reauth,
            team,
            started: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        },
    })
}
