//! Team 空间的运维：状态锁、后台任务与管理请求入口。
//! Free 池、Team 成员与母号都是网关账号（见 `gateway`），这里只维护 Team 关系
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

mod accounts;
mod api;
mod auth;
mod batch;
mod core;
mod gateway;
mod join;
mod json;
mod managers;
mod members;
mod model;
mod policy;
mod reauth_link;
mod refill;
mod rs;
mod sync;
mod transfer;
mod upstream;

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use gateway_fleet_kit::{ErrorCode, Fault, FleetHost, ProtocolRunner, RsPusher, RsReauthorizer};
use serde_json::{Value, json};

use crate::{
    core::{Ctx, State},
    json::{at, new_id, now_iso, set, text},
};

/// 借用上下文与状态的业务 future；调用方写成 `|ctx, st, job| Box::pin(async move { ... })`
pub(crate) type Work<'a> = Pin<Box<dyn Future<Output = Value> + Send + 'a>>;

const JOB_HISTORY: usize = 60;
const SHORT_LOCK_WAIT: Duration = Duration::from_secs(10);
/// 执行中可以在两项之间停下的批量任务，其它任务只能在排队时取消
const CANCELLABLE_KINDS: [&str; 10] = [
    "acquire-team-json",
    "batch-kick",
    "batch-remove-members",
    "check-all",
    "clear-members",
    "fill-all",
    "gateway-migrate",
    "gateway-sync",
    "maintenance",
    "refill-all",
];

/// 后台任务的进度句柄
#[derive(Clone)]
pub(crate) struct Job {
    id: String,
    table: Arc<Mutex<VecDeque<Value>>>,
}

impl Job {
    /// 更新进度；`message` 是给操作员看的当前步骤
    pub(crate) fn progress(&self, done: u64, total: u64, message: &str) {
        self.update(|job| {
            set(
                job,
                "progress",
                json!({ "done": done, "total": total, "message": message }),
            );
        });
    }

    /// 只更新当前步骤说明，保留外层已经写好的完成数与总数
    pub(crate) fn note(&self, message: &str) {
        self.update(|job| {
            if let Some(progress) = job.get_mut("progress").and_then(Value::as_object_mut) {
                progress.insert("message".to_owned(), json!(message));
            }
        });
    }

    /// 操作员是否已请求取消
    /// 批量任务在处理下一项之前检查，已经发往上游的那一项照常做完
    pub(crate) fn cancelled(&self) -> bool {
        let table = match self.table.lock() {
            Ok(table) => table,
            Err(poisoned) => poisoned.into_inner(),
        };
        table
            .iter()
            .find(|job| text(job, "id") == self.id)
            .is_some_and(|job| at(job, "cancelRequested").as_bool() == Some(true))
    }

    fn update(&self, change: impl FnOnce(&mut Value)) {
        let mut table = match self.table.lock() {
            Ok(table) => table,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(job) = table.iter_mut().find(|job| text(job, "id") == self.id) {
            change(job);
        }
    }
}

/// Team 运维服务；一个网关进程只构造一个
pub struct TeamService {
    ctx: Ctx,
    state: tokio::sync::Mutex<Option<State>>,
    jobs: Arc<Mutex<VecDeque<Value>>>,
}

fn busy() -> Fault {
    let mut fault = Fault::new(
        ErrorCode::Conflict,
        "有 Team 任务正在执行，请等它结束后再试",
    );
    fault.http_status = Some(409);
    fault
}

impl TeamService {
    #[must_use]
    pub fn new(
        host: Arc<dyn FleetHost>,
        runner: Arc<dyn ProtocolRunner>,
        pusher: Arc<dyn RsPusher>,
        reauth: Arc<dyn RsReauthorizer>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ctx: Ctx::new(host, runner, pusher, reauth),
            state: tokio::sync::Mutex::new(None),
            jobs: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    /// 管理请求入口；`path` 形如 `state`、`maintenance/check`，`query` 不含 `?`
    pub async fn handle(
        self: &Arc<Self>,
        method: &str,
        path: &str,
        query: &str,
        body: Vec<u8>,
    ) -> Result<Value, Fault> {
        Box::pin(api::route(self, method, path, query, &body)).await
    }

    /// 后台维护心跳；内部按设置决定是否排入一轮维护
    pub async fn maintenance_tick(self: &Arc<Self>) {
        Box::pin(api::maintenance_tick(self)).await;
    }

    /// 丢弃内存中的状态，下次访问时从文档存储重新加载。
    /// 文档被外部直接改写（迁移导入）之后必须调用，否则内存里的旧状态会在下次落盘时覆盖导入结果。
    /// 会等待正在执行的任务结束
    pub async fn reload(&self) {
        let mut guard = self.state.lock().await;
        *guard = None;
        self.ctx.clear_snapshot();
    }

    async fn loaded<'a>(&self, slot: &'a mut Option<State>) -> Result<&'a mut State, Fault> {
        if slot.is_none() {
            let state = State::load(self.ctx.host.as_ref()).await?;
            self.ctx.publish(&state);
            *slot = Some(state);
        }
        slot.as_mut()
            .ok_or_else(|| gateway_fleet_kit::fault("Team 状态尚未加载"))
    }

    /// 对外快照（原 `GET /api/state` 的内容）；首次调用时加载
    pub(crate) async fn snapshot(&self) -> Result<Arc<Value>, Fault> {
        let current = self.ctx.snapshot();
        if !current.is_null() {
            return Ok(current);
        }
        let mut guard = self.state.lock().await;
        self.loaded(&mut guard).await?;
        Ok(self.ctx.snapshot())
    }

    /// 只读或只改本地数据的短操作：最多等 10 秒拿状态锁，拿不到返回 409；结束后落盘并刷新快照
    pub(crate) async fn with_state<F>(&self, work: F) -> Result<Value, Fault>
    where
        F: for<'a> FnOnce(&'a Ctx, &'a mut State) -> Work<'a> + Send,
    {
        let mut guard = tokio::time::timeout(SHORT_LOCK_WAIT, self.state.lock())
            .await
            .map_err(|_| busy())?;
        let state = self.loaded(&mut guard).await?;
        let result = work(&self.ctx, state).await;
        self.ctx.checkpoint(state).await;
        Ok(result)
    }

    /// 需要访问上游的长操作：登记任务后立即返回 `{"job": {...}}`，任务在后台排队拿状态锁执行。
    /// 任务返回的结果对象里 `ok === false` 记为失败，其余记为完成；
    /// `status` 为 202/207 或字符串 `partial`（已部分完成或仍待确认）记为完成并标记 `partial`
    /// 排队时被取消的任务不执行，直接记为失败
    pub(crate) fn spawn_job<F>(self: &Arc<Self>, kind: &str, label: &str, work: F) -> Value
    where
        F: for<'a> FnOnce(&'a Ctx, &'a mut State, &'a Job) -> Work<'a> + Send + 'static,
    {
        let job = Job {
            id: new_id(),
            table: Arc::clone(&self.jobs),
        };
        let record = json!({
            "id": job.id,
            "kind": kind,
            "label": label,
            "status": "queued",
            "createdAt": now_iso(),
            "startedAt": null,
            "finishedAt": null,
            "progress": { "done": 0, "total": 0, "message": "" },
            "partial": false,
            "cancellable": CANCELLABLE_KINDS.contains(&kind),
            "cancelRequested": false,
            "result": null,
            "error": null,
        });
        {
            let mut table = match self.jobs.lock() {
                Ok(table) => table,
                Err(poisoned) => poisoned.into_inner(),
            };
            table.push_front(record.clone());
            // 只淘汰已结束的旧任务，保证排队和执行中的任务始终可查
            while table.len() > JOB_HISTORY {
                let Some(position) = table
                    .iter()
                    .rposition(|item| matches!(text(item, "status").as_str(), "done" | "failed"))
                else {
                    break;
                };
                table.remove(position);
            }
        }
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let mut guard = service.state.lock().await;
            let outcome = if job.cancelled() {
                json::fail(409, "cancelled", "任务在开始前已取消")
            } else {
                job.update(|item| {
                    set(item, "status", json!("running"));
                    set(item, "startedAt", json!(now_iso()));
                });
                match service.loaded(&mut guard).await {
                    Ok(state) => {
                        let result = work(&service.ctx, state, &job).await;
                        service.ctx.checkpoint(state).await;
                        result
                    }
                    Err(error) => json::fail(500, "state_unavailable", &error.message),
                }
            };
            drop(guard);
            let rejected = at(&outcome, "ok").as_bool() == Some(false);
            let status = at(&outcome, "status");
            let partial = (rejected && matches!(status.as_u64(), Some(202 | 207)))
                || status.as_str() == Some("partial");
            let failed = rejected && !partial;
            job.update(|item| {
                set(
                    item,
                    "status",
                    json!(if failed { "failed" } else { "done" }),
                );
                set(item, "finishedAt", json!(now_iso()));
                set(item, "partial", json!(partial));
                if rejected || partial {
                    let message = text(&outcome, "message");
                    let code = text(&outcome, "code");
                    let reason = if !message.is_empty() {
                        message
                    } else if !code.is_empty() {
                        code
                    } else if partial {
                        "部分项目未完成，详见任务明细".to_owned()
                    } else {
                        "任务未完成，详见任务明细".to_owned()
                    };
                    set(item, "error", json!(reason));
                }
                set(item, "result", outcome);
            });
        });
        json!({ "job": record })
    }

    /// 最近的任务，最新的在前
    pub(crate) fn jobs(&self) -> Vec<Value> {
        match self.jobs.lock() {
            Ok(table) => table.iter().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().iter().cloned().collect(),
        }
    }

    pub(crate) fn job(&self, id: &str) -> Option<Value> {
        self.jobs().into_iter().find(|job| text(job, "id") == id)
    }

    /// 请求取消任务并返回它的当前记录；任务不存在时为 `None`
    /// 排队中的任务都能取消，执行中的只有批量任务会在两项之间停下
    /// 其余情形记录不变，由调用方按 `cancelRequested` 判断请求是否被接受
    pub(crate) fn cancel_job(&self, id: &str) -> Option<Value> {
        let mut table = match self.jobs.lock() {
            Ok(table) => table,
            Err(poisoned) => poisoned.into_inner(),
        };
        let job = table.iter_mut().find(|job| text(job, "id") == id)?;
        let accepted = match text(job, "status").as_str() {
            "queued" => true,
            "running" => at(job, "cancellable").as_bool() == Some(true),
            _ => false,
        };
        if accepted {
            set(job, "cancelRequested", json!(true));
        }
        Some(job.clone())
    }

    /// 是否有排队或执行中的任务
    pub(crate) fn has_active_job(&self) -> bool {
        self.jobs()
            .iter()
            .any(|job| matches!(text(job, "status").as_str(), "queued" | "running"))
    }
}
