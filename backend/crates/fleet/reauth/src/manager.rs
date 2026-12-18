//! 管理接口、授权队列与宿主生命周期的组合
#![allow(
    clippy::indexing_slicing,
    reason = "仅用于 serde_json::Value 只读键访问（缺失返回 Null）；切片与 Vec 下标已改为 get"
)]

use crate::{
    automatic, control, deletion, diagnostics, enablement,
    host::{self, admin, fault, now, query},
    native, onboarding, recovery,
    sdk::{
        PluginFault,
        call::management::*,
        client::{HostClient, TypedCall},
    },
    sessions, summary, verification, worker,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;

const DIRECTORY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(15);
const AUTOMATIC_SCAN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const AUTOMATIC_SCAN_BACKLOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const DIRECTORY_PAGE_SIZE: usize = 100;
const LARGE_DIRECTORY_PAGE_SIZE: usize = 200;
const MAX_DIRECTORY_PAGES: usize = 100;

#[derive(Clone, Default)]
pub(crate) struct DirectoryCache {
    state: Arc<Mutex<Option<DirectorySnapshot>>>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}

type DirectorySnapshot = (std::time::Instant, u64, Arc<Vec<Value>>);

impl DirectoryCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn get(&self, host: &HostClient) -> Result<Arc<Vec<Value>>, PluginFault> {
        self.get_or_load(directory_uncached(host)).await
    }

    async fn get_or_load<F>(&self, load: F) -> Result<Arc<Vec<Value>>, PluginFault>
    where
        F: std::future::Future<Output = Result<Vec<Value>, PluginFault>>,
    {
        let mut state = self.state.lock().await;
        let generation = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        if let Some((loaded_at, cached_generation, accounts)) = state.as_ref()
            && *cached_generation == generation
            && loaded_at.elapsed() < DIRECTORY_CACHE_TTL
        {
            return Ok(Arc::clone(accounts));
        }
        let accounts = Arc::new(load.await?);
        if self.generation.load(std::sync::atomic::Ordering::SeqCst) == generation {
            *state = Some((std::time::Instant::now(), generation, Arc::clone(&accounts)));
        } else {
            *state = None;
        }
        Ok(accounts)
    }

    pub(crate) fn invalidate(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut state) = self.state.try_lock() {
            *state = None;
        }
    }
}

#[cfg(test)]
fn automatic_scan_due(last: Option<std::time::Instant>, current: std::time::Instant) -> bool {
    last.is_none_or(|last| current.duration_since(last) >= AUTOMATIC_SCAN_INTERVAL)
}

fn automatic_scan_due_with_backlog(
    last: Option<std::time::Instant>,
    current: std::time::Instant,
    has_backlog: bool,
) -> bool {
    let interval = if has_backlog {
        AUTOMATIC_SCAN_BACKLOG_INTERVAL
    } else {
        AUTOMATIC_SCAN_INTERVAL
    };
    last.is_none_or(|last| current.duration_since(last) >= interval)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportInfo {
    pub(crate) line: usize,
    pub(crate) email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rt_update: Option<bool>,
    // Non-secret idempotency key; never persist login inputs or native tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_start_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rt_fallback_reason: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Job {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) import_info: Option<ImportInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) implementation_version: Option<String>,
    pub(crate) request_id: String,
    pub(crate) account_id: String,
    pub(crate) status: String,
    pub(crate) step: String,
    pub(crate) message: String,
    pub(crate) started_at: Option<u64>,
    pub(crate) finished_at: Option<u64>,
    #[serde(default)]
    pub(crate) workspace_choices: Vec<WorkspaceChoice>,
    #[serde(default)]
    pub(crate) force_workspace_id: Option<String>,
    #[serde(default)]
    pub(crate) free_fallback: bool,
    #[serde(default)]
    pub(crate) automatic: bool,
    #[serde(default)]
    pub(crate) expected_revision: Option<u64>,
    #[serde(default)]
    pub(crate) logout_others: bool,
    #[serde(default)]
    pub(crate) cleanup_started: bool,
    #[serde(default)]
    pub(crate) new_account: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WorkspaceChoice {
    pub(crate) id: String,
}
impl Job {
    pub(crate) fn active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "running")
    }
    pub(crate) fn finish(&mut self, status: &str, message: &str) {
        self.status = status.into();
        self.message = message.into();
        self.step = status.into();
        self.finished_at = Some(now());
    }
    pub(crate) fn finish_without_mailshop_rt(&mut self, message: &str) {
        self.finish("review", message);
        self.step = "mailshop_no_rt".into();
    }
    fn permits_mailshop_retry(&self) -> bool {
        if self.new_account
            || self.import_info.is_some()
            || self.force_workspace_id.is_some()
            || self.free_fallback
            || self.cleanup_started
        {
            return false;
        }
        match self.status.as_str() {
            "failed" => {
                self.step == "login_rejected" || legacy_mailshop_login_failure(&self.message)
            }
            "review" => self.step == "mailshop_no_rt" || legacy_mailshop_no_rt(&self.message),
            _ => false,
        }
    }
}
#[derive(Default, Deserialize)]
pub(crate) struct Queue {
    pub(crate) jobs: Vec<Job>,
    #[serde(default)]
    pub(crate) automation: automatic::Automation,
    #[serde(default, rename = "pendingBatches")]
    pub(crate) pending_batches: Vec<PendingBatch>,
    #[serde(default, rename = "pendingImports")]
    pub(crate) pending_imports: Vec<PendingImportBatch>,
    #[serde(default, rename = "loginFailureHistory")]
    pub(crate) login_failure_history: std::collections::BTreeMap<String, LoginFailure>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingBatch {
    pub(crate) request_id: String,
    pub(crate) account_ids: std::collections::VecDeque<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingImportItem {
    pub(crate) line: usize,
    pub(crate) email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rt_update: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native_start_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started_at: Option<u64>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingImportBatch {
    pub(crate) prefix: String,
    #[serde(default)]
    pub(crate) single: bool,
    pub(crate) items: std::collections::VecDeque<PendingImportItem>,
}
impl PendingImportBatch {
    pub(crate) fn item_request_id(&self, line: usize) -> String {
        if self.single {
            self.prefix.clone()
        } else {
            format!("{}:{line}", self.prefix)
        }
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginFailure {
    pub(crate) failed_at: u64,
    pub(crate) manual_success_at: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mailshop_retry: Option<MailshopRetry>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct MailshopRetry {
    pub(crate) at: u64,
    pub(crate) allowed: bool,
}
impl Job {
    pub(crate) fn authorization_outcome(&self) -> Option<gateway_fleet_kit::AuthorizationOutcome> {
        let status = match self.status.as_str() {
            "failed" if diagnostics::login_failure_category(&self.message) == "account_banned" => {
                "account_banned"
            }
            "success" => "success",
            "failed" => "failed",
            "review" => "review_required",
            _ => return None,
        };
        Some(gateway_fleet_kit::AuthorizationOutcome {
            account_id: self.account_id.clone(),
            import_email: self
                .import_info
                .as_ref()
                .map(|info| info.email.trim().to_lowercase()),
            finished_at: self.finished_at?,
            status,
        })
    }

    pub(crate) fn queued(batch: &str, account_id: String) -> Self {
        Self {
            request_id: format!("{batch}:{account_id}"),
            account_id,
            status: "queued".into(),
            step: "queued".into(),
            message: String::new(),
            started_at: None,
            finished_at: None,
            workspace_choices: vec![],
            force_workspace_id: None,
            free_fallback: false,
            automatic: false,
            expected_revision: None,
            logout_others: true,
            cleanup_started: false,
            new_account: false,
            import_info: None,
            implementation_version: None,
        }
    }
}
impl Queue {
    pub(crate) fn jobs_slice(&self) -> &[Job] {
        &self.jobs
    }
    pub(crate) fn first_pending_batch_id(&self) -> Option<&str> {
        self.pending_batches
            .first()
            .map(|batch| batch.request_id.as_str())
    }
    #[cfg(test)]
    pub(crate) fn push_test_jobs(&mut self, jobs: Vec<Job>) {
        self.jobs.extend(jobs);
    }
    #[cfg(test)]
    pub(crate) fn retain_active_only_for_test(&mut self) {
        self.jobs.retain(Job::active);
    }
    pub(crate) fn login_failure_history(&self) -> std::collections::BTreeMap<String, LoginFailure> {
        let mut history = self.login_failure_history.clone();
        for job in self.jobs.iter().filter(|job| !job.account_id.is_empty()) {
            let Some(at) = job.finished_at else { continue };
            if job.status == "failed" {
                let record = history.entry(job.account_id.clone()).or_default();
                if at > record.failed_at || at == record.failed_at && record.message.is_empty() {
                    record.failed_at = at;
                    record.message = job.message.clone();
                }
            } else if job.status == "success"
                && !job.automatic
                && !job.new_account
                && job.import_info.is_none()
            {
                let record = history.entry(job.account_id.clone()).or_default();
                record.manual_success_at = record.manual_success_at.max(at);
            }
            if job.started_at.is_some() || job.status == "success" {
                let allowed = job.permits_mailshop_retry();
                if allowed
                    || history
                        .get(&job.account_id)
                        .is_some_and(|record| record.mailshop_retry.is_some())
                {
                    let record = history.entry(job.account_id.clone()).or_default();
                    if record
                        .mailshop_retry
                        .as_ref()
                        .is_none_or(|previous| at > previous.at || (at == previous.at && !allowed))
                    {
                        record.mailshop_retry = Some(MailshopRetry { at, allowed });
                    }
                }
            }
        }
        history
    }
    fn permits_mailshop_retry(&self, account_id: &str) -> bool {
        self.login_failure_history
            .get(account_id)
            .is_some_and(|record| {
                record.mailshop_retry.as_ref().is_some_and(|retry| {
                    retry.allowed
                        && retry.at >= record.failed_at
                        && retry.at > record.manual_success_at
                })
            })
    }
    fn login_failures(&self) -> Vec<String> {
        self.login_failure_history()
            .into_iter()
            .filter_map(|(id, record)| (record.failed_at > record.manual_success_at).then_some(id))
            .collect()
    }
    fn login_failure_details(&self) -> std::collections::BTreeMap<String, Value> {
        self.login_failure_history()
            .into_iter()
            .filter(|(_, record)| record.failed_at > record.manual_success_at)
            .map(|(id, record)| {
                let category = diagnostics::login_failure_category(&record.message);
                let message = if record.message.is_empty() {
                    "历史登录失败记录未保存具体原因".to_owned()
                } else {
                    record.message
                };
                (
                    id,
                    json!({"category": category, "message": message, "failedAt": record.failed_at}),
                )
            })
            .collect()
    }
    pub(crate) fn visible_jobs(&self) -> Vec<Job> {
        self.jobs
            .iter()
            .cloned()
            .chain(self.pending_batches.iter().flat_map(|batch| {
                batch
                    .account_ids
                    .iter()
                    .cloned()
                    .map(|id| Job::queued(&batch.request_id, id))
            }))
            .chain(self.pending_imports.iter().flat_map(|batch| {
                batch.items.iter().map(|item| {
                    onboarding::queued_import_job(batch.item_request_id(item.line), item)
                })
            }))
            .collect()
    }
    pub(crate) fn count_batch_active(&self, batch_id: &str) -> (usize, usize) {
        let mut queued = 0usize;
        let mut running = 0usize;
        for job in &self.jobs {
            if job.import_info.is_none()
                && job
                    .request_id
                    .split_once(':')
                    .map(|(prefix, _)| prefix)
                    .unwrap_or(&job.request_id)
                    == batch_id
            {
                if job.status == "queued" {
                    queued += 1;
                } else if job.status == "running" {
                    running += 1;
                }
            }
        }
        for batch in &self.pending_batches {
            if batch.request_id == batch_id {
                queued += batch.account_ids.len();
            }
        }
        (queued, running)
    }
    pub(crate) fn has_active(&self) -> bool {
        self.jobs.iter().any(Job::active)
            || self
                .pending_batches
                .iter()
                .any(|b| !b.account_ids.is_empty())
            || self.pending_imports.iter().any(|b| !b.items.is_empty())
    }
    pub(crate) fn account_active(&self, id: &str) -> bool {
        self.jobs.iter().any(|j| j.account_id == id && j.active())
            || self
                .pending_batches
                .iter()
                .any(|b| b.account_ids.iter().any(|a| a == id))
    }
    fn contains_batch(&self, id: &str) -> bool {
        self.pending_batches.iter().any(|b| b.request_id == id)
            || self
                .jobs
                .iter()
                .any(|j| j.request_id.starts_with(&format!("{id}:")))
    }
    fn take_next_pending(&mut self, position: usize) -> Option<usize> {
        while let Some(batch) = self.pending_batches.first_mut() {
            if let Some(id) = batch.account_ids.pop_front() {
                let job = Job::queued(&batch.request_id, id);
                if batch.account_ids.is_empty() {
                    self.pending_batches.remove(0);
                }
                self.jobs.insert(position, job);
                return Some(position);
            }
            self.pending_batches.remove(0);
        }
        None
    }
    fn take_next_pending_import(&mut self, position: usize) -> Option<usize> {
        while let Some(batch) = self.pending_imports.first_mut() {
            if let Some(item) = batch.items.pop_front() {
                let request_id = batch.item_request_id(item.line);
                let job = onboarding::queued_import_job(request_id, &item);
                if batch.items.is_empty() {
                    self.pending_imports.remove(0);
                }
                self.jobs.insert(position, job);
                return Some(position);
            }
            self.pending_imports.remove(0);
        }
        None
    }
    pub(crate) fn has_pending_import_request(&self, request_id: &str) -> bool {
        self.pending_imports.iter().any(|batch| {
            batch
                .items
                .iter()
                .any(|item| batch.item_request_id(item.line) == request_id)
        })
    }
    fn cancel_pending_imports(&mut self, request: Option<&str>) {
        let mut cancelled = Vec::new();
        for batch in &mut self.pending_imports {
            let prefix = batch.prefix.clone();
            let single = batch.single;
            batch.items.retain(|item| {
                let key = if single {
                    prefix.clone()
                } else {
                    format!("{prefix}:{}", item.line)
                };
                if request.is_none_or(|r| r == key) {
                    let mut job = onboarding::queued_import_job(key, item);
                    job.finish("cancelled", "已取消，尚未开始导入");
                    cancelled.push(job);
                    false
                } else {
                    true
                }
            });
        }
        self.pending_imports.retain(|b| !b.items.is_empty());
        self.jobs.extend(cancelled);
    }
    fn remove_pending(&mut self, ids: &[String]) {
        for batch in &mut self.pending_batches {
            batch.account_ids.retain(|id| !ids.contains(id));
        }
        self.pending_batches.retain(|b| !b.account_ids.is_empty());
    }
    fn cancel_pending(&mut self, request: Option<&str>) {
        let mut cancelled = Vec::new();
        for batch in &mut self.pending_batches {
            batch.account_ids.retain(|id| {
                let key = format!("{}:{id}", batch.request_id);
                if request.is_none_or(|r| r == key) {
                    let mut job = Job::queued(&batch.request_id, id.clone());
                    job.finish("cancelled", "已取消，尚未开始登录");
                    cancelled.push(job);
                    false
                } else {
                    true
                }
            });
        }
        self.pending_batches.retain(|b| !b.account_ids.is_empty());
        self.jobs.extend(cancelled);
    }
}
impl Serialize for Queue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Queue", 4)?;
        state.serialize_field("jobs", &self.visible_jobs())?;
        state.serialize_field("automation", &self.automation)?;
        state.serialize_field("loginFailures", &self.login_failures())?;
        state.serialize_field("loginFailureDetails", &self.login_failure_details())?;
        state.end()
    }
}
pub(crate) struct Manager {
    pub(crate) imports: std::collections::VecDeque<onboarding::Pending>,
    pub(crate) pool_url: String,
    pub(crate) mailshop_rt_api_key: Option<String>,
    pub(crate) mailshop_rt_emails: Option<Vec<String>>,
    pub(crate) mailcom_key: Option<String>,
    pub(crate) runtime: worker::Runtime,
    pub(crate) workers: Vec<worker::Worker>,
    pub(crate) default_concurrency: usize,
    pub(crate) worker_notify: Arc<tokio::sync::Notify>,
    pub(crate) wake_requested: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) drain_until: Option<std::time::Instant>,
    pub(crate) recovered: bool,
    pub(crate) next_refresh_group_check: Option<std::time::Instant>,
    pub(crate) directory_cache: DirectoryCache,
    pub(crate) automatic_scan_at: Option<std::time::Instant>,
    pub(crate) automatic_scan_backlog: bool,
    pub(crate) had_active_jobs: Option<bool>,
    pub(crate) automatic_scan_reset: Arc<std::sync::atomic::AtomicBool>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Submit {
    account_ids: Vec<String>,
    request_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cancel {
    request_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ForceSubmit {
    source_request_id: String,
    workspace_id: String,
    request_id: String,
    confirmation: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FreeFallbackSubmit {
    source_request_id: String,
    request_id: String,
    confirmation: String,
}

fn workspace_choices(output: &Value) -> Vec<WorkspaceChoice> {
    let Some(items) = output["workspaces"].as_array() else {
        return vec![];
    };
    if items.len() > 30 {
        return vec![];
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut choices = vec![];
    for item in items {
        let Some(id) = item["id"].as_str() else {
            return vec![];
        };
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            || !seen.insert(id)
        {
            return vec![];
        }
        choices.push(WorkspaceChoice { id: id.into() });
    }
    choices
}

pub(crate) fn eligible(a: &Value) -> bool {
    a["provider"] == "openai" && a["authenticationKind"] == "oauth"
}
pub(crate) fn notes_valid(a: &Value) -> bool {
    let Some(notes) = a["notes"].as_str() else {
        return false;
    };
    if notes.chars().any(char::is_control) {
        return false;
    }
    gateway_fleet_kit::credential_field_candidates(notes)
        .iter()
        .any(|parts| {
            let (Some(first), Some(second)) = (parts.first(), parts.get(1)) else {
                return false;
            };
            matches!(parts.len(), 3..=5)
                && a["email"]
                    .as_str()
                    .is_some_and(|email| first.trim().eq_ignore_ascii_case(email))
                && !second.is_empty()
                && parts.iter().skip(2).all(|part| !part.trim().is_empty())
        })
}

pub(crate) fn import_notes_valid(email: &str, notes: &str) -> bool {
    if notes.len() > 2000 || notes.contains(['\r', '\n', '\0']) {
        return false;
    }
    gateway_fleet_kit::credential_field_candidates(notes)
        .iter()
        .any(|parts| {
            let Some(first) = parts.first() else {
                return false;
            };
            matches!(parts.len(), 3..=5)
                && first.trim().eq_ignore_ascii_case(email.trim())
                && parts.iter().skip(1).all(|part| !part.is_empty())
                && parts.last().is_some_and(|last| totp_valid(last))
        })
}
pub(crate) fn totp_valid(value: &str) -> bool {
    let secret = value.trim().replace(' ', "").to_ascii_uppercase();
    let core = secret.trim_end_matches('=');
    core.len() >= 16
        && matches!(core.len() % 8, 0 | 2 | 4 | 5 | 7)
        && core.bytes().all(|c| matches!(c, b'A'..=b'Z' | b'2'..=b'7'))
        && (!secret.contains('=') || secret.len().is_multiple_of(8))
}

pub(crate) fn import_proxy_valid(proxy: &str) -> bool {
    let Ok(url) = url::Url::parse(proxy) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
        && url.host_str().is_some()
        && url.query().is_none()
        && url.fragment().is_none()
}
pub(crate) fn settings(a: &Value) -> Value {
    json!({"id":a["id"],"email":a["email"],"name":a["name"],"enabled":a["enabled"],"notes":a["notes"],"groups":a["groups"],"proxy":a["outboundProxyEndpoint"],"weight":a["weight"],"concurrencyLimit":a["concurrencyLimit"],"modelAccess":a["modelAccess"],"accountId":a["accountId"],"userId":a["userId"],"planType":a["planType"],"supplier":a["supplier"],"manualStartsAt":a["manualStartsAt"],"manualExpiresAt":a["manualExpiresAt"]})
}
pub(crate) fn require_idle(a: &Value) -> Result<(), PluginFault> {
    if a["capacity"]["usedSlots"].as_u64() != Some(0) {
        return Err(fault("账号仍有在途请求或并发状态未知，请空闲后重试"));
    }
    Ok(())
}
pub(crate) async fn account_detail_optional(
    host: &HostClient,
    id: &str,
) -> Result<Option<Value>, PluginFault> {
    let (status, bytes) = host::admin_http(
        host,
        "GET",
        &query("/api/admin/accounts/detail", &[("accountId", id)]),
        None,
    )
    .await?;
    if status == 404 {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| fault("账号详情格式无效"))?;
    if !(200..300).contains(&status) || value["code"] != 200 {
        return Err(fault("账号详情读取失败，未确认目录状态"));
    }
    let account = value
        .get("data")
        .and_then(|data| data.get("account"))
        .cloned()
        .ok_or_else(|| fault("账号详情缺少账号数据"))?;
    if account["id"] != id {
        return Err(fault("账号详情身份不匹配"));
    }
    Ok(Some(account))
}
pub(crate) async fn detail(host: &HostClient, id: &str) -> Result<Value, PluginFault> {
    let data = admin(
        host,
        "GET",
        &query("/api/admin/accounts/detail", &[("accountId", id)]),
        None,
    )
    .await?;
    let mut a = data["account"].clone();
    if a["id"] != id || !eligible(&a) {
        return Err(fault("该账号不是适用的 OpenAI OAuth 账号"));
    }
    let reply = host
        .call(
            "host.auth.get_runtime",
            json!({}),
            serde_json::to_vec(&json!({"account_id":id})).map_err(|_| fault("账号参数无效"))?,
        )
        .await
        .map_err(|e| e.into_plugin_fault())?;
    let runtime: Value =
        serde_json::from_slice(&reply.payload).map_err(|_| fault("账号凭据版本读取失败"))?;
    if runtime["account_id"] != id
        || runtime["provider_id"] != "openai"
        || !runtime["credential_revision"].is_u64()
    {
        return Err(fault("账号凭据版本匹配失败"));
    }
    crate::json::set(
        &mut a,
        "_credentialRevision",
        runtime["credential_revision"].clone(),
    );
    crate::json::set(
        &mut a,
        "_credentialState",
        runtime["credential_state"].clone(),
    );
    Ok(a)
}

fn non_empty_identity<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn export_account_matches(account: &Value, id: &str, current: &Value) -> bool {
    if let Some(account_id) = account.get("id") {
        return account_id.as_str() == Some(id);
    }
    let mut compared = false;
    if let (Some(exported), Some(actual)) = (
        non_empty_identity(account, "email"),
        non_empty_identity(current, "email"),
    ) {
        compared = true;
        if exported.trim().to_lowercase() != actual.trim().to_lowercase() {
            return false;
        }
    }
    for key in ["userId", "accountId"] {
        if let (Some(exported), Some(actual)) = (
            non_empty_identity(account, key),
            non_empty_identity(current, key),
        ) {
            compared = true;
            if exported != actual {
                return false;
            }
        }
    }
    compared
}

pub(crate) fn proxy_url_from_export(
    data: &Value,
    id: &str,
    current: &Value,
) -> Result<String, PluginFault> {
    let docs = data
        .get("documents")
        .and_then(Value::as_array)
        .ok_or_else(|| fault("账号代理读取失败"))?;
    let doc = match docs.as_slice() {
        [doc] if doc.get("provider").and_then(Value::as_str) == Some("openai") => doc,
        _ => return Err(fault("账号代理读取失败")),
    };
    let flat = doc.get("accounts").and_then(Value::as_array);
    let legacy = doc
        .get("document")
        .and_then(|document| document.get("accounts"))
        .and_then(Value::as_array);
    let accounts = flat
        .filter(|accounts| !accounts.is_empty())
        .or_else(|| legacy.filter(|accounts| !accounts.is_empty()))
        .or(flat)
        .or(legacy)
        .ok_or_else(|| fault("账号代理读取失败"))?;
    let account = match accounts.as_slice() {
        [account] => account,
        _ => return Err(fault("账号代理匹配失败")),
    };
    if !export_account_matches(account, id, current) {
        return Err(fault("账号代理匹配失败"));
    }
    let text = account
        .get("outboundProxyUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("原账号代理信息不可用"))?;
    let url = url::Url::parse(text).map_err(|_| fault("原账号代理格式无效"))?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") || url.host_str().is_none()
    {
        return Err(fault("原账号代理协议不受支持"));
    }
    Ok(text.to_owned())
}

pub(crate) async fn proxy(host: &HostClient, a: &Value) -> Result<String, PluginFault> {
    // 只在内存中读取单账号完整代理，不保存导出材料
    let id = a["id"].as_str().ok_or_else(|| fault("账号 ID 无效"))?;
    if a["outboundProxyEndpoint"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        return Err(fault("原账号未绑定代理，不会改用直连或其他代理"));
    }
    let data = admin(
        host,
        "GET",
        &query(
            "/api/admin/accounts/export",
            &[("accountIds", id), ("confirm", "export_sensitive_accounts")],
        ),
        None,
    )
    .await?;
    proxy_url_from_export(&data, id, a)
}
async fn paged_directory(
    host: &HostClient,
    path: &str,
    status: Option<&str>,
    page_size: usize,
) -> Result<Vec<Value>, PluginFault> {
    let mut accounts = vec![];
    let mut seen = std::collections::BTreeSet::new();
    let mut expected_total = None;
    for page in 1..=MAX_DIRECTORY_PAGES as u16 {
        let page_text = page.to_string();
        let page_size_text = page_size.to_string();
        let mut params = vec![
            ("provider", "openai"),
            ("page", page_text.as_str()),
            ("pageSize", page_size_text.as_str()),
        ];
        if let Some(status) = status {
            params.push(("status", status));
        }
        let data = admin(host, "GET", &query(path, &params), None).await?;
        let items = data["items"]
            .as_array()
            .ok_or_else(|| fault("账号列表格式无效"))?;
        if items.len() > page_size {
            return Err(fault("账号分页大小无效"));
        }
        let total = validate_directory_page(
            &data,
            items,
            usize::from(page),
            page_size,
            expected_total,
            accounts.len(),
        )?;
        expected_total = total;
        for a in items {
            let id = a["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| fault("账号目录身份无效"))?;
            if !seen.insert(id.to_owned()) {
                return Err(fault("账号目录存在重复分页"));
            }
            accounts.push(a.clone());
        }
        if expected_total.map_or(items.len() < page_size, |total| accounts.len() == total) {
            return Ok(accounts);
        }
    }
    Err(fault("账号超过本次读取上限"))
}

fn validate_directory_page(
    data: &Value,
    items: &[Value],
    page: usize,
    page_size: usize,
    expected_total: Option<usize>,
    account_count: usize,
) -> Result<Option<usize>, PluginFault> {
    let total = data
        .get("page")
        .map(|metadata| {
            let total = metadata["total"]
                .as_u64()
                .and_then(|total| usize::try_from(total).ok())
                .ok_or_else(|| fault("账号分页总数无效"))?;
            if metadata.get("page").is_some_and(|value| value != page)
                || metadata
                    .get("pageSize")
                    .is_some_and(|value| value != page_size)
            {
                return Err(fault("账号分页位置无效"));
            }
            Ok(total)
        })
        .transpose()?;
    if page > 1 && total != expected_total {
        return Err(fault("读取期间账号总数发生变化，请刷新账号列表"));
    }
    let validated_total = if page == 1 { total } else { expected_total };
    if let Some(total) = validated_total {
        if total > page_size.saturating_mul(MAX_DIRECTORY_PAGES) {
            return Err(fault("账号超过本次读取上限"));
        }
        let remaining = total.saturating_sub(account_count);
        if items.len() != remaining.min(page_size) {
            return Err(fault("账号分页与总数不符，请刷新账号列表"));
        }
    }
    Ok(validated_total)
}

pub(crate) async fn directory_uncached(host: &HostClient) -> Result<Vec<Value>, PluginFault> {
    read_directory(host, "/api/admin/accounts", None).await
}

async fn read_directory(
    host: &HostClient,
    path: &str,
    status: Option<&str>,
) -> Result<Vec<Value>, PluginFault> {
    match paged_directory(host, path, status, LARGE_DIRECTORY_PAGE_SIZE).await {
        Err(error) if error.message == host::ADMIN_RESPONSE_TOO_LARGE => {
            paged_directory(host, path, status, DIRECTORY_PAGE_SIZE).await
        }
        result => result,
    }
}

pub(crate) fn account_email_matches(account: &Value, email: &str) -> bool {
    account["email"]
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case(email))
}

pub(crate) async fn accounts_by_email(
    host: &HostClient,
    email: &str,
) -> Result<Vec<Value>, PluginFault> {
    let mut accounts = vec![];
    let mut seen = std::collections::BTreeSet::new();
    for page in 1..=100u16 {
        let page_text = page.to_string();
        let page_size_text = DIRECTORY_PAGE_SIZE.to_string();
        let path = query(
            "/api/admin/accounts",
            &[
                ("provider", "openai"),
                ("search", email),
                ("page", &page_text),
                ("pageSize", &page_size_text),
            ],
        );
        let data = admin(host, "GET", &path, None).await?;
        let items = data["items"]
            .as_array()
            .ok_or_else(|| fault("账号搜索结果格式无效"))?;
        if items.len() > DIRECTORY_PAGE_SIZE {
            return Err(fault("账号搜索分页大小无效"));
        }
        for account in items {
            let id = account["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| fault("账号搜索身份无效"))?;
            if !seen.insert(id.to_owned()) {
                return Err(fault("账号搜索存在重复分页"));
            }
            if account_email_matches(account, email) {
                accounts.push(account.clone());
            }
        }
        if items.len() < DIRECTORY_PAGE_SIZE {
            return Ok(accounts);
        }
    }
    Err(fault("账号搜索结果超过本次读取上限"))
}

fn account_row(a: &Value, groups: Vec<Value>) -> Value {
    json!({"id":a["id"],"name":a["name"],"email":a["email"],"enabled":a["enabled"],"planType":a["planType"],"status":a["status"],"accessTokenExpiresAt":a["accessTokenExpiresAt"],"proxy":a["outboundProxyEndpoint"],"notesValid":notes_valid(a),"groups":groups,"supplier":a["supplier"],"manualExpiresAt":a["manualExpiresAt"],"manualExpiresAtDisplay":a["manualExpiresAtDisplay"],"usage":{"lastUsedAt":a["usage"]["lastUsedAt"],"lastUsedAtDisplay":a["usage"]["lastUsedAtDisplay"],"lastUsedAtFullDisplay":a["usage"]["lastUsedAtFullDisplay"]}})
}
fn rows_from_accounts(
    accounts: &[Value],
    queue: &Queue,
    complete: bool,
) -> Result<Value, PluginFault> {
    let timestamp = now();
    let mut rows = vec![];
    for a in accounts
        .iter()
        .filter(|a| eligible(a) && (complete || a["status"] == "error"))
    {
        let groups = a["groups"]
            .as_array()
            .ok_or_else(|| fault("账号分组格式无效"))?
            .iter()
            .map(
                |group| match (group["id"].as_str(), group["name"].as_str()) {
                    (Some(id), Some(name)) => Ok(json!({"id":id,"name":name})),
                    _ => Err(fault("账号分组格式无效")),
                },
            )
            .collect::<Result<Vec<_>, _>>()?;
        let mut row = account_row(a, groups);
        crate::json::set(
            &mut row,
            "automaticStatus",
            automatic::status(a, queue, timestamp).unwrap_or(Value::Null),
        );
        rows.push(row);
    }
    Ok(json!({"accounts":rows,"complete":complete}))
}
pub(crate) async fn rows(host: HostClient, errors_only: bool) -> Result<Value, PluginFault> {
    let status = errors_only.then_some("error");
    let (accounts, (queue, _)) = tokio::try_join!(
        read_directory(&host, "/api/admin/accounts/reauth-page", status),
        host::load(&host),
    )?;
    rows_from_accounts(&accounts, &queue, !errors_only)
}
fn protocol_error(code: &str) -> &'static str {
    match code {
        "credentials" => "备注格式、邮箱或 2FA 密钥无效",
        "password" => "邮箱或密码错误，请检查原账号备注",
        "mfa" => "2FA 流程未完成，协议未提供具体原因，不能仅凭此提示判断密钥错误",
        "human" => "上游要求人工验证，请手动完成授权",
        "workspace" => "无法匹配原账号工作区，已停止写回",
        "fallback_identity" => "无法确认同一用户的 Free 工作区，已停止写回",
        "authorization" => "RS 授权链接格式无效，尚未发起账号登录",
        "state" => "OAuth state 校验失败，已停止写回",
        "proxy" => "原账号代理连接失败",
        "limited" => "上游登录限流，请稍后手动重试",
        _ => "协议登录未完成，协议未提供具体失败阶段，未自动重试",
    }
}

fn mailshop_login_failure(output: &Value) -> bool {
    let diagnostic = &output["diagnostic"];
    output["event"] == "error"
        && matches!(
            (
                diagnostic["stage"].as_str(),
                diagnostic["reason"].as_str(),
                diagnostic["httpStatus"].as_u64(),
            ),
            (
                Some("email_verify"),
                Some("email_code_required"),
                Some(200) | None
            ) | (
                Some("password"),
                Some("password_rejected"),
                Some(400 | 401 | 403)
            ) | (
                Some("mfa_verify"),
                Some("mfa_code_invalid" | "mfa_code_expired"),
                Some(400 | 401 | 403 | 409)
            )
        )
}

fn legacy_mailshop_login_failure(message: &str) -> bool {
    const EMAIL_REQUIRED: &str = "邮箱验证码验证：上游要求邮箱验证码，当前任务不支持人工补码续跑";
    const EMAIL_REQUIRED_STATUSES: &[u16] = &[200];
    const LOGIN_REJECTED_STATUSES: &[u16] = &[400, 401, 403];
    const MFA_REJECTED_STATUSES: &[u16] = &[400, 401, 403, 409];
    message == EMAIL_REQUIRED
        || [
            (EMAIL_REQUIRED, EMAIL_REQUIRED_STATUSES),
            ("密码验证：上游拒绝邮箱或密码", LOGIN_REJECTED_STATUSES),
            (
                "提交 2FA 动态码：上游明确返回动态码无效",
                MFA_REJECTED_STATUSES,
            ),
            (
                "提交 2FA 动态码：上游明确返回动态码已过期",
                MFA_REJECTED_STATUSES,
            ),
        ]
        .iter()
        .any(|(reason, statuses)| {
            message.strip_prefix(reason).is_some_and(|suffix| {
                statuses
                    .iter()
                    .any(|status| suffix.starts_with(&format!("（HTTP {status}）")))
            })
        })
}

fn legacy_mailshop_no_rt(message: &str) -> bool {
    message == "Mailshop RT 获取超时或进程退出，未写回，不会自动重试"
        || message
            .strip_prefix("GMX RT 回退：")
            .and_then(|detail| detail.strip_suffix("，未写回；未自动重试"))
            .is_some_and(|detail| {
                [
                    "请求 Mailshop 超时",
                    "Mailshop 连接失败或响应中断",
                    "Mailshop 账号任务失败",
                    "Mailshop 接口返回失败",
                    "Mailshop 请求失败",
                    "Mailshop 请求资料无效",
                    "Mailshop 响应格式无效",
                    "Mailshop 未返回可用的 RT",
                ]
                .iter()
                .any(|reason| detail.starts_with(reason))
            })
}

async fn mailshop_target(
    host: &HostClient,
    account_id: &str,
    snapshot: &Value,
    automatic: bool,
) -> Result<Value, PluginFault> {
    if automatic && !control::enabled(host, true).await? {
        return Err(fault("自动授权已关闭"));
    }
    let account = detail(host, account_id).await?;
    require_idle(&account)?;
    if account["status"] != "error"
        || account["_credentialRevision"].as_u64().is_none()
        || account["_credentialRevision"] != snapshot["credentialRevision"]
        || account["outboundProxyId"] != snapshot["outboundProxyId"]
        || settings(&account) != snapshot["settings"]
        || !account["email"]
            .as_str()
            .and_then(|email| email.rsplit_once('@'))
            .is_some_and(|(_, domain)| domain.eq_ignore_ascii_case("gmx.com"))
        || !["accountId", "userId", "planType", "outboundProxyEndpoint"]
            .iter()
            .all(|field| {
                account[*field]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            })
        || !notes_valid(&account)
    {
        return Err(fault(
            "原 GMX 账号身份、状态、固定代理或凭据版本不满足 RT 更新条件",
        ));
    }
    let proxy = proxy(host, &account).await?;
    if snapshot["originalProxy"].as_str() != Some(proxy.as_str()) {
        return Err(fault("原 GMX 账号固定代理已变化"));
    }
    Ok(account)
}

impl Manager {
    fn mailshop_enabled_for(&self, account: &Value) -> bool {
        self.mailshop_rt_api_key.is_some()
            && account["status"] == "error"
            && account["email"].as_str().is_some_and(|email| {
                email
                    .rsplit_once('@')
                    .is_some_and(|(_, domain)| domain.eq_ignore_ascii_case("gmx.com"))
                    && self.mailshop_rt_emails.as_ref().is_none_or(|emails| {
                        emails
                            .iter()
                            .any(|allowed| allowed.eq_ignore_ascii_case(email))
                    })
            })
    }

    async fn start_mailshop(
        &mut self,
        account: &Value,
        mut snapshot: Value,
        request_id: String,
    ) -> Result<worker::Worker, PluginFault> {
        let key = self
            .mailshop_rt_api_key
            .as_deref()
            .ok_or_else(|| fault("未配置 Mailshop RT 接口"))?;
        let input = json!({"action":"mailshop_rt","notes":account["notes"],"email":account["email"],"mailshopRtApiKey":key});
        crate::json::set(&mut snapshot, "mailshopRt", json!(true));
        let account_id = account["id"].as_str().unwrap_or_default().to_owned();
        self.runtime
            .start(
                input,
                String::new(),
                snapshot,
                request_id,
                account_id,
                false,
                Arc::clone(&self.worker_notify),
            )
            .await
    }

    fn is_draining(&self) -> bool {
        self.drain_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    #[expect(dead_code, reason = "原插件保留的导入并发检测辅助方法")]
    fn has_import_worker(&self) -> bool {
        self.workers.iter().any(|worker| worker.is_import)
    }

    fn worker_ready(worker: &mut worker::Worker) -> Result<bool, PluginFault> {
        let (has_result, drained) = {
            let data = worker
                .output
                .lock()
                .map_err(|_| fault("协议结果读取失败"))?;
            (data.result.is_some(), data.drained)
        };
        if has_result {
            return Ok(true);
        }
        if worker.snapshot["mailshopRt"] == true
            && (now().saturating_sub(worker.started) > 120000 || drained)
        {
            return Ok(true);
        }
        if now().saturating_sub(worker.started) > 420000 {
            return Ok(true);
        }
        if worker
            .child
            .try_wait()
            .map_err(|_| fault("协议进程状态不可用"))?
            .is_some()
            && drained
        {
            return Ok(true);
        }
        Ok(false)
    }

    fn find_ready_worker_index(&mut self) -> Result<Option<usize>, PluginFault> {
        for (index, worker) in self.workers.iter_mut().enumerate() {
            if Self::worker_ready(worker)? {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    pub(crate) fn needs_pump_tick(&mut self) -> bool {
        if self
            .wake_requested
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return true;
        }
        for worker in &mut self.workers {
            if matches!(Self::worker_ready(worker), Ok(true)) {
                return true;
            }
        }
        false
    }

    fn next_queued_position(&self, queue: &mut Queue) -> Option<usize> {
        let queued = queue.jobs.iter().position(|job| {
            job.status == "queued"
                && !self.workers.iter().any(|worker| {
                    worker.request_id == job.request_id
                        || (!job.account_id.is_empty() && worker.account_id == job.account_id)
                })
        });
        match queued {
            Some(position) => {
                let waits = queue
                    .jobs
                    .get(position)
                    .is_some_and(|job| onboarding::waits_for_authorization_batch(self, queue, job));
                if waits {
                    queue.take_next_pending(position).or(Some(position))
                } else {
                    Some(position)
                }
            }
            None => queue
                .take_next_pending(queue.jobs.len())
                .or_else(|| queue.take_next_pending_import(queue.jobs.len())),
        }
    }

    async fn harvest_worker(
        &mut self,
        host: &HostClient,
        mut current: worker::Worker,
    ) -> Result<(), PluginFault> {
        let (mut queue, mut version) = host::load(host).await?;
        let output = current
            .output
            .lock()
            .map_err(|_| fault("协议结果读取失败"))?
            .result
            .take();
        let position = queue
            .jobs
            .iter()
            .position(|j| j.request_id == current.request_id);
        let Some(mut position) = position else {
            return Ok(());
        };
        let Some(job) = queue.jobs.get_mut(position) else {
            return Ok(());
        };
        if let Some(output) = output {
            if current.snapshot["mailshopRt"] == true {
                let Some(rt) = output["refreshToken"].as_str().filter(|rt| {
                    output["event"] == "mailshop_rt"
                        && !rt.is_empty()
                        && rt.len() <= 32768
                        && rt.bytes().all(|byte| byte.is_ascii_graphic())
                }) else {
                    job.finish_without_mailshop_rt(&format!(
                        "GMX RT：{}，未写回；未自动重试",
                        diagnostics::mailshop_failure(&output)
                    ));
                    host::save(host, &queue, version).await?;
                    let _ = summary::sync_from_queue(host, &queue, None, None).await;
                    return Ok(());
                };
                let result = async {
                    let account =
                        mailshop_target(host, &job.account_id, &current.snapshot, job.automatic)
                            .await?;
                    let revision = account["_credentialRevision"]
                        .as_u64()
                        .ok_or_else(|| fault("原账号凭据版本不可用"))?;
                    native::replace_rt(
                        host,
                        &account,
                        revision,
                        rt,
                        native::RtReplacementMode::Mailshop,
                    )
                    .await
                }
                .await;
                match result {
                    Ok(true) => job.finish(
                        "success",
                        "RS 已写回 Mailshop RT，已确认移入 GPT Pro 分组，原启停和固定代理保持",
                    ),
                    Ok(false) => job.finish(
                        "success",
                        "RS 已验证并写回 Mailshop RT，套餐与工作区已读回，原启停和固定代理保持",
                    ),
                    Err(error) => {
                        job.finish("review", &format!("GMX RT：{}；未自动重试", error.message))
                    }
                }
                host::save(host, &queue, version).await?;
                let _ = summary::sync_from_queue(host, &queue, None, None).await;
                return Ok(());
            }
            if current.snapshot["phase"] == "cleanup" {
                job.step = "verify_refresh".into();
                let id = job.account_id.clone();
                let request_id = current.request_id.clone();
                let flow = current.flow.clone();
                let started = current.started;
                let snapshot = current.snapshot.clone();
                host::save(host, &queue, version).await?;
                let launched = match sessions::verify(host, &id, &snapshot, &output).await {
                    Ok((input, next)) => {
                        self.runtime
                            .start(
                                input,
                                flow,
                                next,
                                request_id.clone(),
                                id.clone(),
                                false,
                                Arc::clone(&self.worker_notify),
                            )
                            .await
                    }
                    Err(error) => Err(error),
                };
                match launched {
                    Ok(mut worker) => {
                        worker.started = started;
                        self.workers.push(worker);
                    }
                    Err(error) => {
                        let (mut latest, version) = host::load(host).await?;
                        if let Some(job) = latest
                            .jobs
                            .iter_mut()
                            .find(|job| job.request_id == request_id)
                        {
                            job.finish(
                                "review",
                                &format!(
                                    "{}；请核对设备、原生 RT 与账号启停，不会自动重放",
                                    error.message
                                ),
                            );
                        }
                        host::save(host, &latest, version).await?;
                        let _ = summary::sync_from_queue(host, &latest, None, None).await;
                    }
                }
                return Ok(());
            }
            if current.snapshot["phase"] == "verify" {
                let id = job.account_id.clone();
                let request_id = current.request_id.clone();
                let snapshot = current.snapshot.clone();
                job.step = "verify_refresh".into();
                host::save(host, &queue, version).await?;
                let verified = sessions::finish(host, &id, &snapshot, &output).await;
                let (mut latest, version) = host::load(host).await?;
                match verified {
                    Ok(()) => {
                        let message = format!(
                            "{}；已登出其他设备，本次原生 RT 刷新及写回已确认",
                            snapshot["successMessage"]
                                .as_str()
                                .unwrap_or("新授权已写回")
                        );
                        if let Some(job) = latest
                            .jobs
                            .iter_mut()
                            .find(|job| job.request_id == request_id)
                        {
                            job.finish("success", &message);
                            if snapshot["successStep"] == "free" {
                                job.step = "free".into();
                            }
                        }
                    }
                    Err(error) => {
                        if let Some(job) = latest
                            .jobs
                            .iter_mut()
                            .find(|job| job.request_id == request_id)
                        {
                            job.finish(
                                "review",
                                &format!(
                                    "{}；请核对账号启停、设备退出与 RT 状态，不会自动重试",
                                    error.message
                                ),
                            );
                        }
                    }
                }
                host::save(host, &latest, version).await?;
                let _ = summary::sync_from_queue(host, &latest, None, None).await;
                return Ok(());
            }
            let login_rejected = mailshop_login_failure(&output);
            if current.snapshot["mailshopEligible"] == true
                && login_rejected
                && let Ok(account) =
                    mailshop_target(host, &job.account_id, &current.snapshot, job.automatic).await
            {
                job.step = "mailshop_rt".into();
                job.message = "原生登录失败，正在请求 Mailshop RT".into();
                let request = job.request_id.clone();
                host::save(host, &queue, version).await?;
                let snapshot = std::mem::take(&mut current.snapshot);
                drop(current);
                let worker = self.start_mailshop(&account, snapshot, request).await?;
                self.workers.push(worker);
                return Ok(());
            }
            if matches!(
                output["event"].as_str(),
                Some(
                    "complete"
                        | "free_fallback"
                        | "forced_workspace"
                        | "forced_free"
                        | "team_upgrade"
                        | "workspace_recovered"
                )
            ) {
                job.step = "saving".into();
                let importing = job.import_info.is_some();
                if importing {
                    host::save(host, &queue, version).await?;
                }
                crate::json::set(&mut current.snapshot, "flowId", json!(current.flow));
                let result = native::complete(
                    host,
                    queue
                        .jobs
                        .get(position)
                        .ok_or_else(|| fault("任务记录缺失"))?,
                    &mut current.snapshot,
                    &output,
                )
                .await;
                if importing {
                    (queue, version) = host::load(host).await?;
                    position = queue
                        .jobs
                        .iter()
                        .position(|job| job.request_id == current.request_id)
                        .ok_or_else(|| fault("导入任务记录未确认"))?;
                }
                let Some(job) = queue.jobs.get_mut(position) else {
                    return Ok(());
                };
                match result {
                    Ok((message, free)) => {
                        if job.new_account {
                            job.account_id = current.snapshot["createdAccountId"]
                                .as_str()
                                .ok_or_else(|| fault("新增账号 ID 未确认"))?
                                .to_owned();
                        }
                        job.finish("success", &message);
                        if free {
                            job.step = "free".into();
                        }
                    }
                    Err(error) => {
                        if job.new_account
                            && job.account_id.is_empty()
                            && let Some(id) = current.snapshot["createdAccountId"].as_str()
                        {
                            job.account_id = id.to_owned();
                        }
                        job.finish("review",&format!("原生授权或归组未确认：{}；请核对账号启停及提交回执，不会自动改走插件换取 RT",error.message));
                    }
                }
            } else {
                let code = output["code"].as_str().unwrap_or_default();
                let fallback = if job.new_account && code == "workspace" {
                    "新账号的工作区选择未完成，未提交 RS 原生授权"
                } else {
                    protocol_error(code)
                };
                let message = diagnostics::message(&output, fallback);
                job.finish("failed", &message);
                if output["code"] == "workspace" && job.force_workspace_id.is_none() {
                    job.step = "workspace".into();
                    job.workspace_choices = workspace_choices(&output);
                } else if login_rejected && current.snapshot["acceptCurrentProfile"] == true {
                    job.step = "login_rejected".into();
                }
            }
            let Some(job) = queue.jobs.get_mut(position) else {
                return Ok(());
            };
            if job.status == "success" {
                let id = job.account_id.clone();
                let request_id = current.request_id.clone();
                let success_message = job.message.clone();
                let success_step = job.step.clone();
                let logout = job.logout_others && !job.new_account;
                job.status = "running".into();
                job.finished_at = None;
                if logout {
                    job.step = "other_sessions".into();
                    job.cleanup_started = true;
                    host::save(host, &queue, version).await?;
                    let snapshot = current.snapshot.clone();
                    let prepared =
                        sessions::prepare(host, &id, &output["deviceId"], &snapshot).await;
                    let launched = match prepared {
                        Ok((input, mut next)) => {
                            crate::json::set(&mut next, "successMessage", json!(success_message));
                            crate::json::set(&mut next, "successStep", json!(success_step));
                            self.runtime
                                .start(
                                    input,
                                    current.flow.clone(),
                                    next,
                                    request_id.clone(),
                                    id.clone(),
                                    false,
                                    Arc::clone(&self.worker_notify),
                                )
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    match launched {
                        Ok(mut worker) => {
                            worker.started = current.started;
                            self.workers.push(worker);
                        }
                        Err(error) => {
                            let (mut latest, version) = host::load(host).await?;
                            if let Some(job) = latest
                                .jobs
                                .iter_mut()
                                .find(|job| job.request_id == request_id)
                            {
                                job.finish(
                                    "review",
                                    &format!(
                                        "新授权已写回，设备退出未完成：{}；请核对账号启停状态",
                                        error.message
                                    ),
                                );
                            }
                            host::save(host, &latest, version).await?;
                            let _ = summary::sync_from_queue(host, &latest, None, None).await;
                        }
                    }
                    return Ok(());
                }
                job.step = "verify_refresh".into();
                host::save(host, &queue, version).await?;
                let verified = verification::finish(host, &id, &current.snapshot).await;
                let (mut latest, version) = host::load(host).await?;
                match verified {
                    Ok(()) => {
                        let message = format!("{success_message}；本次原生 RT 刷新及保存已确认");
                        latest
                            .jobs
                            .iter_mut()
                            .find(|j| j.request_id == current.request_id)
                            .ok_or_else(|| fault("授权任务记录未确认"))?
                            .finish("success", &message);
                        if success_step == "free" {
                            latest
                                .jobs
                                .iter_mut()
                                .find(|j| j.request_id == current.request_id)
                                .ok_or_else(|| fault("授权任务记录未确认"))?
                                .step = "free".into();
                        }
                    }
                    Err(error) => latest
                        .jobs
                        .iter_mut()
                        .find(|j| j.request_id == current.request_id)
                        .ok_or_else(|| fault("授权任务记录未确认"))?
                        .finish(
                            "review",
                            &format!(
                                "{}；请核对已保存 RT 与账号启停，不会自动重放",
                                error.message
                            ),
                        ),
                }
                host::save(host, &latest, version).await?;
                let _ = summary::sync_from_queue(host, &latest, None, None).await;
                return Ok(());
            }
        } else if current.snapshot["mailshopRt"] == true
            && (now().saturating_sub(current.started) > 120000 || {
                let state = current
                    .output
                    .lock()
                    .map_err(|_| fault("协议结果读取失败"))?;
                state.drained && state.result.is_none()
            })
        {
            job.finish_without_mailshop_rt("Mailshop RT 获取超时或进程退出，未写回，不会自动重试");
        } else if now().saturating_sub(current.started) > 420000 {
            let message = if job.cleanup_started {
                "设备退出或 RT 验证超时，账号保持暂停，请人工核对，不会自动重试"
            } else {
                "协议登录超时，未自动重试"
            };
            job.finish(
                if job.cleanup_started {
                    "review"
                } else {
                    "failed"
                },
                message,
            );
        } else {
            let message = if job.cleanup_started {
                "设备退出进程异常结束，账号保持暂停，请核对设备与 RT 状态"
            } else {
                "协议进程已退出，未取得有效回调"
            };
            job.finish(
                if job.cleanup_started {
                    "review"
                } else {
                    "failed"
                },
                message,
            );
        }
        host::save(host, &queue, version).await?;
        let _ = summary::sync_from_queue(host, &queue, None, None).await;
        Ok(())
    }

    pub(crate) async fn recover(&mut self, host: &HostClient) -> Result<(), PluginFault> {
        if self.recovered {
            return Ok(());
        }
        let (mut queue, version) = host::load(host).await?;
        let mut changed = false;
        for job in &mut queue.jobs {
            if job.active() {
                if !onboarding::finish_interrupted_import(job, true) {
                    let message = if job.cleanup_started {
                        "历史任务被中断，账号可能已暂停；请核对设备退出、已保存 RT 与启停状态，不会自动重试"
                    } else {
                        "插件进程已重启，原生授权或启停状态可能尚未确认，请先核对账号与提交回执后手动处理"
                    };
                    job.finish("interrupted", message);
                }
                changed = true;
            }
        }
        if !queue.pending_imports.is_empty() {
            for batch in queue.pending_imports.drain(..) {
                let prefix = batch.prefix;
                let single = batch.single;
                for item in batch.items {
                    let key = if single {
                        prefix.clone()
                    } else {
                        format!("{prefix}:{}", item.line)
                    };
                    let mut job = onboarding::queued_import_job(key, &item);
                    job.finish(
                        "interrupted",
                        "插件进程已重启，待导入资料已不在内存，请核对账号后重新提交，未自动重放",
                    );
                    queue.jobs.push(job);
                }
            }
            changed = true;
        }
        if changed {
            host::save(host, &queue, version).await?;
        }
        let _ = summary::sync_from_queue(host, &queue, None, None).await;
        self.recovered = true;
        Ok(())
    }
    pub(crate) async fn tick(
        &mut self,
        host: &HostClient,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), PluginFault> {
        let result = self.tick_inner(host, deadline).await;
        if self.had_active_jobs == Some(true) {
            self.directory_cache.invalidate();
        }
        result
    }

    async fn tick_inner(
        &mut self,
        host: &HostClient,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), PluginFault> {
        self.recover(host).await?;
        let (mut queue, mut version) = host::load(host).await?;
        if self
            .automatic_scan_reset
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.automatic_scan_at = None;
            self.automatic_scan_backlog = false;
            self.directory_cache.invalidate();
        }
        let active_jobs = queue.has_active();
        if self.had_active_jobs == Some(true) && !active_jobs {
            self.directory_cache.invalidate();
        }
        self.had_active_jobs = Some(active_jobs);
        // SDK 取消父调用时会直接丢弃 future，跳过原调用的错误收尾。
        // 此时已持久化的 running 意图可能还在，但准备资料或取出的 worker
        // 已随 future 释放。管理锁保证这里不会与仍在执行的同步阶段重叠。
        // 只收尾无本地 worker 的任务，绝不重新提交未知结果的原生操作。
        let mut orphaned = false;
        for job in &mut queue.jobs {
            if job.status == "running"
                && !self
                    .workers
                    .iter()
                    .any(|worker| worker.request_id == job.request_id)
            {
                if !onboarding::finish_interrupted_import(job, false) {
                    job.finish(
                        "review",
                        "后台调用已中断，执行结果未确认；请核对账号、原生授权回执与固定代理，未自动重放",
                    );
                }
                orphaned = true;
            }
        }
        if orphaned {
            host::save(host, &queue, version).await?;
            let _ = summary::sync_from_queue(host, &queue, None, None).await;
            onboarding::prune(self, &queue);
            return Ok(());
        }
        if !queue.automation.enabled {
            let mut cancelled = false;
            for job in &mut queue.jobs {
                if job.automatic && job.status == "queued" {
                    job.finish("cancelled", "已关闭自动授权，尚未开始的自动任务已取消");
                    cancelled = true;
                }
            }
            if cancelled {
                host::save(host, &queue, version).await?;
                let _ = summary::sync_from_queue(host, &queue, None, None).await;
                return Ok(());
            }
        }
        let mut harvested = false;
        while let Some(index) = self.find_ready_worker_index()? {
            let current = self.workers.remove(index);
            self.harvest_worker(host, current).await?;
            harvested = true;
        }
        if harvested {
            (queue, version) = host::load(host).await?;
        }
        if !self.workers.is_empty() {
            let mut step_changed = false;
            for worker in &self.workers {
                if worker.snapshot["mailshopRt"] == true {
                    continue;
                }
                let step = worker
                    .output
                    .lock()
                    .map_err(|_| fault("协议进度读取失败"))?
                    .step
                    .clone();
                if !step.is_empty()
                    && let Some(job) = queue
                        .jobs
                        .iter_mut()
                        .find(|j| j.request_id == worker.request_id)
                    && job.step != step
                {
                    job.step = step;
                    step_changed = true;
                }
            }
            if step_changed {
                host::save(host, &queue, version).await?;
                (queue, version) = host::load(host).await?;
            }
        }
        onboarding::prune(self, &queue);
        if !queue.has_active() && self.workers.is_empty() {
            self.reconcile_refreshed_free_accounts(host).await;
        }
        let concurrency = control::concurrency(host, self.default_concurrency)
            .await
            .unwrap_or(self.default_concurrency)
            .clamp(1, 16);
        let active_manual = queue.jobs.iter().any(|j| j.active() && !j.automatic);
        let active_auto = queue
            .jobs
            .iter()
            .filter(|j| j.active() && j.automatic)
            .count();
        if queue.automation.enabled && !active_manual && active_auto < concurrency {
            let scan_at = std::time::Instant::now();
            if automatic_scan_due_with_backlog(
                self.automatic_scan_at,
                scan_at,
                self.automatic_scan_backlog,
            ) {
                self.automatic_scan_at = Some(scan_at);
                let result =
                    automatic::scan(host, &self.directory_cache, &mut queue, concurrency).await;
                host::save(host, &queue, version).await?;
                let added = result?;
                self.automatic_scan_backlog = added > 0;
                // 入队后读取新的状态版本，在本次通知内开始，不等待补偿计时器
                (queue, version) = host::load(host).await?;
            }
        }
        if self.is_draining() {
            return Ok(());
        }
        let limit = control::concurrency(host, self.default_concurrency)
            .await
            .unwrap_or(self.default_concurrency);
        let mut started_any = false;
        while self.workers.len() < limit {
            if started_any && deadline.is_some_and(|stop| std::time::Instant::now() >= stop) {
                break;
            }
            if started_any {
                (queue, version) = host::load(host).await?;
            }
            let Some(position) = self.next_queued_position(&mut queue) else {
                break;
            };
            if queue
                .jobs
                .get(position)
                .is_some_and(|job| job.import_info.is_some())
            {
                // 仅当导入任务是「已有账号 RT 覆盖」且该账号正在被其他 worker 操作时才避免冲突；
                // 新增账号导入可按全局 concurrency 并发拉起 worker 并行执行。
                if onboarding::advance(self, host, &mut queue, version, position).await? {
                    started_any = true;
                    continue;
                }
            }
            started_any = true;
            let retry_mailshop = queue
                .jobs
                .get(position)
                .is_some_and(|job| !job.automatic && queue.permits_mailshop_retry(&job.account_id));
            let job = queue
                .jobs
                .get_mut(position)
                .ok_or_else(|| fault("任务记录缺失"))?;
            let starting_request_id = job.request_id.clone();
            let starting_account_id = job.account_id.clone();
            let starting_is_import = job.import_info.is_some() || job.new_account;
            job.status = "running".into();
            job.step = "preparing".into();
            if job.import_info.is_none() {
                job.started_at = Some(now());
            } else {
                job.started_at.get_or_insert_with(now);
            }
            job.implementation_version = None;
            // 凭据发送前先持久化意图，中断任务不自动恢复
            host::save(host, &queue, version).await?;
            let result=async {
                self.runtime.prepare().await?;
                let job = queue
                    .jobs
                    .get(position)
                    .ok_or_else(|| fault("任务记录缺失"))?;
                native::reconcile_saved_team(host, job).await?;
                let a=detail(host,&job.account_id).await?;
                require_idle(&a)?;
                if job.expected_revision.is_some_and(|revision| a["_credentialRevision"].as_u64() != Some(revision)) { return Err(fault("提交后账号凭据版本已变化，未重新登录")); }
                if job.automatic && (!control::enabled(host, queue.automation.enabled).await? || !automatic::ready(&a) || job.expected_revision != a["_credentialRevision"].as_u64()) {
                    return Err(fault("自动授权条件或账号版本已变化，未发起登录，不会自动重试"))
                }
                if !notes_valid(&a){return Err(fault("备注须为与原账号邮箱一致的 邮箱----密码----2FA 或 邮箱----密码----邮箱密码----2FA"))}
                let proxy=proxy(host,&a).await?;
                let recover_workspace = recovery::missing_workspace(&settings(&a)) && job.force_workspace_id.is_none() && !job.free_fallback;
                if recover_workspace { let old = recovery::credential(host, &job.account_id).await?; if Some(old.credential_revision) != a["_credentialRevision"].as_u64() { return Err(fault("补齐工作区前凭据版本变化，未发起登录")); } recovery::validate_existing_binding(&recovery::tokens(&old), &settings(&a))?; }
                let accept_current_profile = !job.new_account && job.import_info.is_none()
                    && job.force_workspace_id.is_none() && !job.free_fallback && !recover_workspace;
                let mut snapshot=json!({"settings":settings(&a),"credentialRevision":a["_credentialRevision"],"recoverWorkspace":recover_workspace,"acceptCurrentProfile":accept_current_profile});
                if accept_current_profile && self.mailshop_enabled_for(&a) {
                    crate::json::set(&mut snapshot, "mailshopEligible", json!(true));
                    crate::json::set(
                        &mut snapshot,
                        "outboundProxyId",
                        a["outboundProxyId"].clone(),
                    );
                    crate::json::set(&mut snapshot, "originalProxy", json!(&proxy));
                    if retry_mailshop {
                        let account = mailshop_target(host, &job.account_id, &snapshot, false).await?;
                        let (mut latest, version) = host::load(host).await?;
                        let pending = latest.jobs.iter_mut().find(|item| {
                            item.request_id == job.request_id && item.status == "running" && item.step == "preparing"
                        })
                            .ok_or_else(|| fault("授权任务记录未确认"))?;
                        pending.step = "mailshop_rt".into();
                        pending.message = "根据上次失败记录，本次直接请求 Mailshop RT".into();
                        host::save(host, &latest, version).await?;
                        return self.start_mailshop(&account, snapshot, job.request_id.clone()).await;
                    }
                }
                let start=admin(host,"POST","/api/admin/accounts/oauth/start",Some(json!({"provider":"openai","name":a["name"],"accountId":a["id"]}))).await?;
                let flow=start["flowId"].as_str().ok_or_else(||fault("RS 授权流程无效"))?.to_owned();
                let input=json!({"notes":a["notes"],"email":a["email"],"proxy":proxy,"authorizationUrl":start["authorizationUrl"],"accountId":a["accountId"],"userId":a["userId"],"planType":a["planType"],"forceWorkspaceId":job.force_workspace_id,"forceFree":job.free_fallback,"automatic":job.automatic,"recoverWorkspace":recover_workspace,"acceptCurrentProfile":accept_current_profile,"mailcomKey":self.mailcom_key.clone()});
                self.runtime.start(input,flow,snapshot,job.request_id.clone(),starting_account_id,starting_is_import,Arc::clone(&self.worker_notify)).await
            }.await;
            match result {
                Ok(worker) => {
                    self.workers.push(worker);
                }
                Err(error) => {
                    let (mut latest, version) = host::load(host).await?;
                    latest
                        .jobs
                        .iter_mut()
                        .find(|j| j.request_id == starting_request_id)
                        .ok_or_else(|| fault("授权任务记录未确认"))?
                        .finish("failed", &error.message);
                    host::save(host, &latest, version).await?;
                    let _ = summary::sync_from_queue(host, &latest, None, None).await;
                }
            }
        }
        Ok(())
    }
}

pub(crate) async fn queue_payload(
    host: &HostClient,
    queue: &Queue,
    view: Option<summary::SummaryView>,
    default_concurrency: usize,
) -> Result<Value, PluginFault> {
    let mut value = serde_json::to_value(queue).map_err(|_| fault("任务编码失败"))?;
    let (summary_view, concurrency) = tokio::join!(
        async {
            match view {
                Some(view) => view,
                None => summary::read_view(host, queue).await.unwrap_or_else(|_| {
                    summary::build_view(&summary::SummaryState::default(), queue)
                }),
            }
        },
        control::concurrency(host, default_concurrency),
    );
    let concurrency = concurrency.unwrap_or(default_concurrency);
    if let Some(object) = value.as_object_mut() {
        if let Some(batch) = summary_view.batch_summary {
            object.insert(
                "batchSummary".into(),
                serde_json::to_value(batch).map_err(|_| fault("批次统计编码失败"))?,
            );
        }
        object.insert(
            "latestOutcomes".into(),
            serde_json::to_value(summary_view.latest_outcomes)
                .map_err(|_| fault("账号授权结果编码失败"))?,
        );
        object.insert("concurrency".into(), json!(concurrency));
    }
    Ok(value)
}

pub(crate) async fn handle(
    manager: &mut Manager,
    call: TypedCall<ManagementRequest>,
) -> Result<Value, PluginFault> {
    if !call.request.query.is_empty()
        || call.payload.len()
            > if matches!(call.request.path.as_str(), "api/submit" | "api/import-line") {
                2 * 1024 * 1024
            } else {
                16384
            }
    {
        return Err(fault("插件请求参数无效"));
    }
    if call.request.method == "GET" {
        if !call.payload.is_empty() {
            return Err(fault("查询不能包含正文"));
        }
        return match call.request.path.as_str() {
            "api/accounts" => rows(call.host.clone(), false).await,
            "api/accounts-errors" => rows(call.host.clone(), true).await,
            "api/jobs" => {
                let (queue, _) = host::load(&call.host).await?;
                queue_payload(&call.host, &queue, None, manager.default_concurrency).await
            }
            _ => Err(fault("路由不存在")),
        };
    }
    if call.request.method != "POST" {
        return Err(fault("请求方法不支持"));
    }
    manager.recover(&call.host).await?;
    if call.request.path == "api/runtime-check" {
        if call.payload != b"{}" {
            return Err(fault("请求格式无效"));
        }
        manager.runtime.prepare().await?;
        return Ok(json!({"ready":true}));
    }
    if call.request.path == "api/import-line" {
        manager.drain_until = None;
        let reply = onboarding::submit(manager, &call).await;
        if reply.is_ok() {
            manager
                .wake_requested
                .store(true, std::sync::atomic::Ordering::SeqCst);
            manager.worker_notify.notify_one();
        }
        return reply;
    }
    if call.request.path == "api/import" {
        manager.drain_until = None;
        let reply = onboarding::submit_legacy(manager, &call).await;
        if reply.is_ok() {
            manager
                .wake_requested
                .store(true, std::sync::atomic::Ordering::SeqCst);
            manager.worker_notify.notify_one();
        }
        return reply;
    }
    let (mut queue, version) = host::load(&call.host).await?;
    let mut submitted_batch: Option<(String, usize)> = None;
    match call.request.path.as_str() {
        "api/enable" => {
            let ids = enablement::enable(&call.host, &queue, &call.payload).await?;
            manager.directory_cache.invalidate();
            let mut payload =
                queue_payload(&call.host, &queue, None, manager.default_concurrency).await?;
            if let Some(object) = payload.as_object_mut() {
                object.insert("enabledAccountIds".into(), json!(ids));
            }
            return Ok(payload);
        }
        "api/delete" => {
            let ids = deletion::remove(&call.host, &call.payload).await?;
            manager.directory_cache.invalidate();
            let removed = queue
                .jobs
                .iter()
                .filter(|j| ids.contains(&j.account_id))
                .map(|j| j.request_id.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            manager.workers.retain(|w| {
                !removed.contains(w.request_id.as_str()) && !ids.contains(&w.account_id)
            });
            queue.jobs.retain(|j| !ids.contains(&j.account_id));
            queue
                .login_failure_history
                .retain(|id, _| !ids.contains(id));
            queue.remove_pending(&ids);
            host::save(&call.host, &queue, version).await.map_err(|_| {
                fault("账号已从 RS 网关删除，但插件任务列表同步失败，请刷新核对；不会自动重复删除")
            })?;
            let view = summary::sync_from_queue(&call.host, &queue, None, Some(&ids))
                .await
                .ok();
            let mut payload =
                queue_payload(&call.host, &queue, view, manager.default_concurrency).await?;
            if let Some(object) = payload.as_object_mut() {
                object.insert("deletedAccountIds".into(), json!(ids));
            }
            return Ok(payload);
        }
        "api/submit" => {
            let request: Submit =
                serde_json::from_slice(&call.payload).map_err(|_| fault("提交格式无效"))?;
            if request.account_ids.is_empty() {
                return Err(fault("请选择要重新授权的账号"));
            }
            if uuid::Uuid::parse_str(&request.request_id).is_err()
                || request
                    .account_ids
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != request.account_ids.len()
                || request.account_ids.iter().any(|id| {
                    id.is_empty()
                        || id.len() > 128
                        || !id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                })
            {
                return Err(fault("账号或请求标识无效"));
            }
            if queue.contains_batch(&request.request_id) {
                return queue_payload(&call.host, &queue, None, manager.default_concurrency).await;
            }
            if request
                .account_ids
                .iter()
                .any(|id| queue.account_active(id))
            {
                return Err(fault("选择的账号已有进行中的任务"));
            }
            manager.drain_until = None;
            let _ = summary::sync_from_queue(&call.host, &queue, None, None).await;
            let mut completed = queue.jobs.iter().filter(|job| !job.active()).count();
            queue.jobs.retain(|job| {
                if !job.active() && completed > 100 {
                    completed -= 1;
                    false
                } else {
                    true
                }
            });
            submitted_batch = Some((request.request_id.clone(), request.account_ids.len()));
            queue.pending_batches.push(PendingBatch {
                request_id: request.request_id,
                account_ids: request.account_ids.into(),
            });
        }
        "api/force-submit" => {
            let request: ForceSubmit =
                serde_json::from_slice(&call.payload).map_err(|_| fault("强制授权参数无效"))?;
            if request.confirmation != "replace_workspace_and_disable"
                || uuid::Uuid::parse_str(&request.request_id).is_err()
            {
                return Err(fault("必须由管理员确认工作区替换并停止调度"));
            }
            let source = queue
                .jobs
                .iter()
                .find(|j| j.request_id == request.source_request_id)
                .cloned()
                .ok_or_else(|| fault("原失败任务已失效，请重新检测"))?;
            let key = format!("{}:{}", request.request_id, source.account_id);
            if queue.jobs.iter().any(|j| j.request_id == key) {
                return Ok(json!({"jobs":queue.visible_jobs()}));
            }
            if source.status != "failed"
                || source.step != "workspace"
                || !source
                    .workspace_choices
                    .iter()
                    .any(|w| w.id == request.workspace_id)
                || queue
                    .jobs
                    .iter()
                    .rev()
                    .find(|j| j.account_id == source.account_id)
                    .is_none_or(|j| j.request_id != source.request_id)
                || queue.jobs.iter().filter(|j| j.active()).count() >= 100
            {
                return Err(fault("工作区选择或原任务已变化，请重新检测"));
            }
            let account = detail(&call.host, &source.account_id).await?;
            require_idle(&account)?;
            if account["accountId"] == request.workspace_id
                || account["userId"].as_str().is_none_or(str::is_empty)
            {
                return Err(fault("原账号身份不完整或无需强制替换"));
            }
            let mut completed = queue.jobs.iter().filter(|job| !job.active()).count();
            queue.jobs.retain(|job| {
                if !job.active() && completed > 100 {
                    completed -= 1;
                    false
                } else {
                    true
                }
            });
            queue.jobs.push(Job {
                request_id: key,
                account_id: source.account_id,
                status: "queued".into(),
                step: "queued".into(),
                message: "管理员已确认替换工作区并停止调度".into(),
                started_at: None,
                finished_at: None,
                workspace_choices: vec![],
                force_workspace_id: Some(request.workspace_id),
                free_fallback: false,
                automatic: false,
                expected_revision: None,
                logout_others: true,
                cleanup_started: false,
                new_account: false,
                import_info: None,
                implementation_version: None,
            });
        }
        "api/free-fallback" => {
            let request: FreeFallbackSubmit =
                serde_json::from_slice(&call.payload).map_err(|_| fault("退回 Free 参数无效"))?;
            if request.confirmation != "fallback_free_and_disable"
                || uuid::Uuid::parse_str(&request.request_id).is_err()
            {
                return Err(fault("必须由管理员确认退回 Free 并停止调度"));
            }
            let source = queue
                .jobs
                .iter()
                .find(|j| j.request_id == request.source_request_id)
                .cloned()
                .ok_or_else(|| fault("原失败任务已失效，请重新检测"))?;
            let key = format!("{}:{}", request.request_id, source.account_id);
            if queue.jobs.iter().any(|j| j.request_id == key) {
                return Ok(json!({"jobs":queue.visible_jobs()}));
            }
            if source.status != "failed"
                || source.step != "workspace"
                || !source.workspace_choices.is_empty()
                || queue
                    .jobs
                    .iter()
                    .rev()
                    .find(|j| j.account_id == source.account_id)
                    .is_none_or(|j| j.request_id != source.request_id)
                || queue.jobs.iter().filter(|j| j.active()).count() >= 100
            {
                return Err(fault("只能对没有候选工作区的最新失败任务执行退回 Free"));
            }
            let account = detail(&call.host, &source.account_id).await?;
            require_idle(&account)?;
            if account["userId"].as_str().is_none_or(str::is_empty) {
                return Err(fault("原账号身份不完整，不能退回 Free"));
            }
            queue.jobs.push(Job {
                request_id: key,
                account_id: source.account_id,
                status: "queued".into(),
                step: "queued".into(),
                message: "管理员已确认退回同一用户 Free 并停止调度".into(),
                started_at: None,
                finished_at: None,
                workspace_choices: vec![],
                force_workspace_id: None,
                free_fallback: true,
                automatic: false,
                expected_revision: None,
                logout_others: true,
                cleanup_started: false,
                new_account: false,
                import_info: None,
                implementation_version: None,
            });
        }
        "api/cancel" => {
            let request: Cancel =
                serde_json::from_slice(&call.payload).map_err(|_| fault("取消参数无效"))?;
            if request.request_id.is_none() {
                control::set(&call.host, false).await?;
                queue.automation.enabled = false;
            }
            queue.cancel_pending(request.request_id.as_deref());
            queue.cancel_pending_imports(request.request_id.as_deref());
            for job in &mut queue.jobs {
                if job.active()
                    && request
                        .request_id
                        .as_ref()
                        .is_none_or(|id| id == &job.request_id)
                {
                    let message = if job.cleanup_started {
                        "历史任务已取消，账号可能已暂停；请人工核对已保存授权，不会自动重放"
                    } else {
                        "已取消，不会重新提交授权回调"
                    };
                    job.finish("cancelled", message);
                    manager.workers.retain(|w| w.request_id != job.request_id);
                }
            }
        }
        _ => return Err(fault("路由不存在")),
    }
    if call.request.path == "api/submit" {
        host::save_with_limit(&call.host, &queue, version, 240 * 1024).await?;
    } else {
        host::save(&call.host, &queue, version).await?;
    }
    let view = summary::sync_from_queue(
        &call.host,
        &queue,
        submitted_batch
            .as_ref()
            .map(|(id, count)| (id.as_str(), *count)),
        None,
    )
    .await
    .ok();
    if matches!(call.request.path.as_str(), "api/submit" | "api/cancel") {
        manager.directory_cache.invalidate();
        manager
            .wake_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        manager.worker_notify.notify_one();
    }
    onboarding::prune(manager, &queue);
    queue_payload(&call.host, &queue, view, manager.default_concurrency).await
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

    #[test]
    fn authorization_outcome_requires_explicit_ban_diagnostic() {
        let mut job = Job::queued("manual", "a".into());
        assert!(job.authorization_outcome().is_none());
        job.finish("failed", "HTTP 403");
        assert_eq!(job.authorization_outcome().unwrap().status, "failed");
        job.finish(
            "failed",
            "提交 2FA 动态码：账号已被封禁或停用，上游拒绝继续登录（HTTP 403）",
        );
        assert_eq!(
            job.authorization_outcome().unwrap().status,
            "account_banned"
        );
    }

    #[test]
    fn login_failure_survives_history_trimming_and_only_manual_success_clears_it() {
        let mut queue = Queue::default();
        let mut failure = Job::queued("manual", "a".into());
        let reason = "邮箱验证码验证：上游要求邮箱验证码，当前任务不支持人工补码续跑（HTTP 200）";
        failure.finish("failed", reason);
        failure.finished_at = Some(10);
        queue.jobs.push(failure.clone());
        queue = serde_json::from_value(host::queue_value(&queue, 256 * 1024).unwrap()).unwrap();
        queue.jobs.clear();
        assert_eq!(queue.login_failures(), vec!["a"]);
        assert_eq!(
            queue.login_failure_details()["a"]["category"],
            "email_verification"
        );
        assert_eq!(queue.login_failure_details()["a"]["message"], reason);
        let mut success = Job::queued("automatic", "a".into());
        success.finish("success", "自动授权成功");
        success.finished_at = Some(20);
        success.automatic = true;
        queue.jobs.push(success.clone());
        queue = serde_json::from_value(host::queue_value(&queue, 256 * 1024).unwrap()).unwrap();
        assert_eq!(queue.login_failures(), vec!["a"]);
        assert_eq!(queue.login_failure_details()["a"]["message"], reason);
        success.automatic = false;
        success.finished_at = Some(30);
        queue.jobs.push(success);
        queue = serde_json::from_value(host::queue_value(&queue, 256 * 1024).unwrap()).unwrap();
        queue.jobs = vec![failure.clone()];
        assert!(queue.login_failures().is_empty());
        assert!(queue.login_failure_details().is_empty());
        failure.message =
            "提交 2FA 动态码：账号已被封禁或停用，上游拒绝继续登录（HTTP 403）".into();
        failure.finished_at = Some(40);
        queue.jobs.push(failure);
        assert_eq!(queue.login_failures(), vec!["a"]);
        assert_eq!(
            queue.login_failure_details()["a"]["category"],
            "account_banned"
        );
    }

    #[test]
    fn mailshop_retry_evidence_survives_trimming_but_newer_unknown_or_success_blocks_it() {
        let mut queue = Queue::default();
        let mut rejected = Job::queued("first", "account".into());
        rejected.started_at = Some(10);
        rejected.finish("failed", "密码验证：上游拒绝邮箱或密码（HTTP 401）");
        rejected.finished_at = Some(11);
        queue.jobs.push(rejected.clone());
        let mut cancelled = Job::queued("pending", "account".into());
        cancelled.finish("cancelled", "尚未开始登录");
        cancelled.finished_at = Some(12);
        queue.jobs.push(cancelled);
        queue = serde_json::from_value(host::queue_value(&queue, 256 * 1024).unwrap()).unwrap();
        queue.jobs.clear();
        assert!(queue.permits_mailshop_retry("account"));

        for status in ["review", "success", "interrupted"] {
            let mut newer = Job::queued("second", "account".into());
            newer.started_at = Some(13);
            newer.finish(status, "原生写回或处理结果");
            newer.finished_at = Some(14);
            queue.jobs = vec![rejected.clone(), newer];
            let mut saved: Queue =
                serde_json::from_value(host::queue_value(&queue, 256 * 1024).unwrap()).unwrap();
            saved.jobs.clear();
            assert!(!saved.permits_mailshop_retry("account"), "{status}");
        }
        queue
            .login_failure_history
            .get_mut("account")
            .unwrap()
            .manual_success_at = 15;
        assert!(!queue.permits_mailshop_retry("account"));
    }

    #[test]
    fn mailshop_retry_recognizes_only_confirmed_legacy_failures() {
        let mut job = Job::queued("legacy", "account".into());
        job.finish(
            "failed",
            "邮箱验证码验证：上游要求邮箱验证码，当前任务不支持人工补码续跑（HTTP 200）",
        );
        assert!(job.permits_mailshop_retry());
        job.new_account = true;
        assert!(!job.permits_mailshop_retry());
        job.new_account = false;
        job.finish("failed", "密码验证：上游拒绝邮箱或密码（HTTP 429）");
        assert!(!job.permits_mailshop_retry());
        job.finish(
            "review",
            "GMX RT 回退：请求 Mailshop 超时，未写回；未自动重试",
        );
        assert!(job.permits_mailshop_retry());
        job.finish(
            "review",
            "GMX RT 回退：RS 未确认 RT 更新，请核对原账号；未自动重试",
        );
        assert!(!job.permits_mailshop_retry());
    }

    #[test]
    fn old_marks_keep_unknown_causes_and_available_history_fills_them() {
        let mut queue: Queue = serde_json::from_value(
            json!({"jobs":[],"loginFailureHistory":{"a":{"failedAt":10,"manualSuccessAt":0}}}),
        )
        .unwrap();
        assert_eq!(queue.login_failure_details()["a"]["category"], "other");
        assert_eq!(
            queue.login_failure_details()["a"]["message"],
            "历史登录失败记录未保存具体原因"
        );
        let mut failure = Job::queued("legacy", "a".into());
        failure.finish(
            "failed",
            "密码验证：上游拒绝请求，未取得可公开的具体原因（HTTP 403）",
        );
        failure.finished_at = Some(10);
        queue.jobs.push(failure);
        let stored = host::queue_value(&queue, 256 * 1024).unwrap();
        queue = serde_json::from_value(stored).unwrap();
        queue.jobs.clear();
        assert_eq!(queue.login_failure_details()["a"]["category"], "other");
        assert!(
            queue.login_failure_details()["a"]["message"]
                .as_str()
                .unwrap()
                .contains("HTTP 403")
        );
    }

    #[test]
    fn large_failure_batches_retain_causes_within_the_existing_state_budget() {
        let mut queue = Queue::default();
        let reason = "提交 2FA 动态码：账号已被封禁或停用，上游拒绝继续登录（HTTP 403）";
        for index in 0..1001u64 {
            let mut job = Job::queued("batch", format!("acct_{index:032}"));
            job.finish("failed", reason);
            job.finished_at = Some(1794500000000 + index);
            queue.jobs.push(job);
        }
        let stored = host::queue_value(&queue, 256 * 1024).unwrap();
        assert!(serde_json::to_vec(&stored).unwrap().len() <= 256 * 1024);
        queue = serde_json::from_value(stored).unwrap();
        assert!(queue.jobs.len() < 1001);
        assert_eq!(queue.login_failure_details().len(), 1001);
        assert!(queue.login_failure_details().values().all(|detail| detail["message"] == reason && detail["category"] == "account_banned"));
    }

    #[test]
    fn all_oauth_plans_are_eligible_but_other_credentials_are_not() {
        for plan in [
            json!("free"),
            json!(" Free "),
            json!("plus"),
            json!("pro"),
            json!("team"),
            json!("business"),
            Value::Null,
        ] {
            assert!(eligible(
                &json!({"provider":"openai","authenticationKind":"oauth","planType":plan})
            ));
        }
        assert!(!eligible(
            &json!({"provider":"openai","authenticationKind":"api_key","planType":"free"})
        ));
        assert!(!eligible(
            &json!({"provider":"other","authenticationKind":"oauth","planType":"free"})
        ));
    }
    #[test]
    fn display_fields_use_manual_expiry_and_safe_usage_projection() {
        let a = json!({"id":"synthetic", "supplier":"Vendor A", "manualExpiresAt":"2026-11-21T00:00:00Z", "manualExpiresAtDisplay":"2026-11-21 00:00:00", "accessTokenExpiresAt":"2026-10-28T00:00:00Z", "usage":{"lastUsedAt":"2026-10-27T12:00:00Z", "lastUsedAtDisplay":"3分钟前", "lastUsedAtFullDisplay":"2026-10-27 12:00:00", "secret":"excluded"}, "accessToken":"excluded"});
        let row = account_row(&a, vec![]);
        assert_eq!(row["supplier"], a["supplier"]);
        assert_eq!(row["manualExpiresAt"], a["manualExpiresAt"]);
        assert_ne!(row["manualExpiresAt"], row["accessTokenExpiresAt"]);
        assert_eq!(row["usage"]["lastUsedAtDisplay"], "3分钟前");
        assert!(!row.to_string().contains("excluded"));
        assert!(account_row(&json!({}), vec![])["manualExpiresAt"].is_null());
    }

    #[test]
    fn exact_email_lookup_ignores_case_and_partial_hits() {
        let account = json!({"id":"a","email":"User@Example.com"});
        assert!(account_email_matches(&account, "user@example.COM"));
        assert!(!account_email_matches(&account, "user@example.com.au"));
        assert!(!account_email_matches(
            &json!({"id":"b","email":"other@example.com"}),
            "user@example.com"
        ));
    }

    #[test]
    fn directory_page_totals_and_positions_must_remain_consistent() {
        let first_items = (0..LARGE_DIRECTORY_PAGE_SIZE)
            .map(|index| json!({"id":format!("account-{index}")}))
            .collect::<Vec<_>>();
        let first = json!({"page":{"page":1,"pageSize":200,"total":250}});
        assert_eq!(
            validate_directory_page(&first, &first_items, 1, LARGE_DIRECTORY_PAGE_SIZE, None, 0,)
                .unwrap(),
            Some(250)
        );

        let second_items = (200..250)
            .map(|index| json!({"id":format!("account-{index}")}))
            .collect::<Vec<_>>();
        let second = json!({"page":{"page":2,"pageSize":200,"total":250}});
        assert_eq!(
            validate_directory_page(
                &second,
                &second_items,
                2,
                LARGE_DIRECTORY_PAGE_SIZE,
                Some(250),
                first_items.len(),
            )
            .unwrap(),
            Some(250)
        );

        let changed_total = json!({"page":{"page":2,"pageSize":200,"total":251}});
        assert!(
            validate_directory_page(
                &changed_total,
                &second_items,
                2,
                LARGE_DIRECTORY_PAGE_SIZE,
                Some(250),
                first_items.len(),
            )
            .is_err()
        );

        let wrong_page = json!({"page":{"page":3,"pageSize":200,"total":250}});
        assert!(
            validate_directory_page(
                &wrong_page,
                &second_items,
                2,
                LARGE_DIRECTORY_PAGE_SIZE,
                Some(250),
                first_items.len(),
            )
            .is_err()
        );

        let short_page = &second_items[..second_items.len() - 1];
        assert!(
            validate_directory_page(
                &second,
                short_page,
                2,
                LARGE_DIRECTORY_PAGE_SIZE,
                Some(250),
                first_items.len(),
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn directory_cache_singleflights_and_invalidates() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = DirectoryCache::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = Arc::clone(&calls);
        let second_calls = Arc::clone(&calls);
        let first = cache.get_or_load(async {
            first_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok::<Vec<Value>, PluginFault>(vec![json!({"id":"a"})])
        });
        let second = cache.get_or_load(async {
            second_calls.fetch_add(1, Ordering::SeqCst);
            Ok::<Vec<Value>, PluginFault>(vec![json!({"id":"b"})])
        });
        let (first, second) = tokio::join!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.unwrap()[0]["id"], "a");
        assert_eq!(second.unwrap()[0]["id"], "a");

        cache.invalidate();
        let third = cache
            .get_or_load(async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok::<Vec<Value>, PluginFault>(vec![json!({"id":"c"})])
            })
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(third[0]["id"], "c");
    }

    #[test]
    fn background_scan_is_rate_limited_to_five_minutes() {
        let now = std::time::Instant::now();
        assert!(automatic_scan_due(None, now));
        assert!(!automatic_scan_due(
            Some(now),
            now + std::time::Duration::from_secs(299)
        ));
        assert!(automatic_scan_due(
            Some(now),
            now + std::time::Duration::from_secs(300)
        ));
        assert!(!automatic_scan_due_with_backlog(
            Some(now),
            now + std::time::Duration::from_secs(14),
            true
        ));
        assert!(automatic_scan_due_with_backlog(
            Some(now),
            now + std::time::Duration::from_secs(15),
            true
        ));
    }

    const EXPORT_BODY_SENTINEL: &str = "export-body-sentinel-7f0c";

    fn export_current() -> Value {
        json!({
            "id": "acct_local",
            "email": "User@Example.COM",
            "userId": "user_123",
            "accountId": "account_456",
            "outboundProxyEndpoint": "http://127.0.0.1:9000"
        })
    }

    fn exported_proxy(account: Value) -> Value {
        json!({
            "documents": [{
                "provider": "openai",
                "accounts": [account]
            }]
        })
    }

    fn assert_proxy_error(data: &Value, current: &Value, expected: &str) {
        let error = proxy_url_from_export(data, "acct_local", current).unwrap_err();
        assert_eq!(error.message, expected);
        assert!(!error.message.contains(EXPORT_BODY_SENTINEL));
        assert!(error.details.is_none());
    }

    #[test]
    fn proxy_export_reads_flat_v366_account_without_id() {
        let data = exported_proxy(json!({
            "authenticationKind": "oauth",
            "label": EXPORT_BODY_SENTINEL,
            "email": " user@example.com ",
            "userId": "user_123",
            "accountId": "account_456",
            "outboundProxyUrl": "http://127.0.0.1:8080"
        }));
        let current = export_current();
        assert_eq!(
            proxy_url_from_export(&data, "acct_local", &current).unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            proxy_url_from_export(&data, "acct_local", &json!({"email": "USER@EXAMPLE.COM"}))
                .unwrap(),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn proxy_export_reads_nested_v363_account_with_id() {
        let data = json!({
            "documents": [{
                "provider": "openai",
                "document": {
                    "accounts": [{
                        "id": "acct_local",
                        "outboundProxyUrl": "socks5h://127.0.0.1:1080"
                    }]
                }
            }]
        });
        assert_eq!(
            proxy_url_from_export(&data, "acct_local", &export_current()).unwrap(),
            "socks5h://127.0.0.1:1080"
        );
    }

    #[test]
    fn proxy_export_falls_back_to_nested_accounts_when_flat_accounts_empty() {
        let data = json!({
            "documents": [{
                "provider": "openai",
                "accounts": [],
                "document": {
                    "accounts": [{
                        "id": "acct_local",
                        "outboundProxyUrl": "https://proxy.example.test:8443"
                    }]
                }
            }]
        });
        assert_eq!(
            proxy_url_from_export(&data, "acct_local", &export_current()).unwrap(),
            "https://proxy.example.test:8443"
        );
    }

    #[test]
    fn proxy_export_requires_exactly_one_document() {
        let current = export_current();
        for documents in [
            json!([]),
            json!([{"provider": "openai"}, {"provider": "openai"}]),
        ] {
            let data = json!({"documents": documents});
            assert_proxy_error(&data, &current, "账号代理读取失败");
        }
    }

    #[test]
    fn proxy_export_rejects_non_openai_document() {
        let data = json!({
            "documents": [{
                "provider": "anthropic",
                "label": EXPORT_BODY_SENTINEL,
                "accounts": [{"id": "acct_local", "outboundProxyUrl": "http://127.0.0.1:8080"}]
            }]
        });
        assert_proxy_error(&data, &export_current(), "账号代理读取失败");
    }

    #[test]
    fn proxy_export_rejects_account_count_other_than_one() {
        let current = export_current();
        let two = exported_proxy(json!({
            "id": "acct_local",
            "outboundProxyUrl": "http://127.0.0.1:8080"
        }));
        let mut two_accounts = two;
        let duplicate = two_accounts["documents"][0]["accounts"][0].clone();
        two_accounts["documents"][0]["accounts"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        assert_proxy_error(&two_accounts, &current, "账号代理匹配失败");
        assert_proxy_error(&exported_proxy(json!(null)), &current, "账号代理匹配失败");
        let empty = json!({
            "documents": [{"provider": "openai", "accounts": []}]
        });
        assert_proxy_error(&empty, &current, "账号代理匹配失败");
        let missing = json!({"documents": [{"provider": "openai"}]});
        assert_proxy_error(&missing, &current, "账号代理读取失败");
    }

    #[test]
    fn proxy_export_rejects_missing_outbound_proxy() {
        let data = exported_proxy(json!({
            "label": EXPORT_BODY_SENTINEL,
            "email": "user@example.com",
            "userId": "user_123",
            "accountId": "account_456"
        }));
        assert_proxy_error(&data, &export_current(), "原账号代理信息不可用");
    }

    #[test]
    fn proxy_export_rejects_invalid_proxy_url_format() {
        let data = exported_proxy(json!({
            "label": EXPORT_BODY_SENTINEL,
            "email": "user@example.com",
            "userId": "user_123",
            "accountId": "account_456",
            "outboundProxyUrl": "not a valid proxy url"
        }));
        assert_proxy_error(&data, &export_current(), "原账号代理格式无效");
    }

    #[test]
    fn proxy_export_rejects_unsupported_proxy_protocol() {
        let data = exported_proxy(json!({
            "label": EXPORT_BODY_SENTINEL,
            "email": "user@example.com",
            "userId": "user_123",
            "accountId": "account_456",
            "outboundProxyUrl": "ftp://proxy.example.test:21"
        }));
        assert_proxy_error(&data, &export_current(), "原账号代理协议不受支持");
    }

    #[test]
    fn proxy_export_rejects_mismatched_shared_identity_without_id() {
        let current = json!({
            "email": "user@example.com",
            "userId": "user_123",
            "accountId": "account_456"
        });
        for field in ["email", "userId", "accountId"] {
            let mut account = json!({
                "label": EXPORT_BODY_SENTINEL,
                "email": " USER@example.com ",
                "userId": "user_123",
                "accountId": "account_456",
                "outboundProxyUrl": "http://127.0.0.1:8080"
            });
            account[field] = json!(if field == "email" {
                "other@example.com"
            } else {
                "other-id"
            });
            assert_proxy_error(&exported_proxy(account), &current, "账号代理匹配失败");
        }
    }

    #[test]
    fn proxy_export_rejects_legacy_id_mismatch() {
        let data = json!({
            "documents": [{
                "provider": "openai",
                "document": {
                    "accounts": [{
                        "id": "acct_other",
                        "label": EXPORT_BODY_SENTINEL,
                        "outboundProxyUrl": "http://127.0.0.1:8080"
                    }]
                }
            }]
        });
        assert_proxy_error(&data, &export_current(), "账号代理匹配失败");
    }

    #[test]
    fn proxy_export_rejects_account_without_comparable_identity() {
        let account = json!({
            "label": EXPORT_BODY_SENTINEL,
            "email": null,
            "userId": "  ",
            "outboundProxyUrl": "http://127.0.0.1:8080"
        });
        let current = json!({"email": "", "accountId": "account_456"});
        assert_proxy_error(&exported_proxy(account), &current, "账号代理匹配失败");
    }

    #[test]
    fn proxy_export_error_messages_do_not_include_export_body() {
        let current = export_current();
        let cases = [
            (
                json!({
                    "documents": [{
                        "provider": "anthropic",
                        "document": {"accounts": [{"label": EXPORT_BODY_SENTINEL}]}
                    }]
                }),
                "账号代理读取失败",
            ),
            (
                exported_proxy(json!({
                    "label": EXPORT_BODY_SENTINEL,
                    "email": "other@example.com",
                    "userId": "user_123",
                    "accountId": "account_456",
                    "outboundProxyUrl": "http://127.0.0.1:8080"
                })),
                "账号代理匹配失败",
            ),
            (
                exported_proxy(json!({
                    "label": EXPORT_BODY_SENTINEL,
                    "email": "user@example.com",
                    "userId": "user_123",
                    "accountId": "account_456",
                    "outboundProxyUrl": "ftp://proxy.example.test:21"
                })),
                "原账号代理协议不受支持",
            ),
        ];
        for (data, expected) in cases {
            assert_proxy_error(&data, &current, expected);
        }
    }
}
