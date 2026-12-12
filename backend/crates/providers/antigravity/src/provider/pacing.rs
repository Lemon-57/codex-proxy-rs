//! Antigravity 账号出站节拍、裸 429 软避让与有界诊断样本记录契约

use crate::transport::{WireCompatOptions, unsent};
use gateway_core::{
    account::ProviderAccountId,
    error::{ProviderError, ProviderErrorKind as Kind},
    lifecycle::{CancellationToken, Deadline},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

// 账号时间戳表超过该规模时顺手清理陈旧条目，保证进程内状态有界
const PACER_PRUNE_THRESHOLD: usize = 1024;
const PACER_STALE_AFTER: Duration = Duration::from_secs(600);
// 单条诊断样本的入站正文上限，超出直接跳过，避免内存目录膨胀
const SAMPLE_MAX_INBOUND_BYTES: usize = 2 * 1024 * 1024;
// 非 JSON 正文仅保留前缀，避免把大段二进制写入诊断目录
const SAMPLE_TEXT_PREFIX_BYTES: usize = 64 * 1024;
const SAMPLE_REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RuntimeTuningPolicy {
    pub(crate) wire_compat: WireCompatOptions,
    pub(crate) bare429_soft_avoid: Duration,
    pub(crate) account_pacing: Duration,
    pub(crate) sample_capture_dir: Option<PathBuf>,
    pub(crate) sample_capture_max: usize,
    pub(crate) sample_capture_include_body: bool,
}

impl RuntimeTuningPolicy {
    pub(crate) fn from_env() -> Self {
        let parse_bool = |name: &str, default: bool| -> bool {
            std::env::var(name)
                .ok()
                .map(|raw| {
                    matches!(
                        raw.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                .unwrap_or(default)
        };
        let parse_u64 = |name: &str, default: u64| -> u64 {
            std::env::var(name)
                .ok()
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .unwrap_or(default)
        };
        let sample_capture_dir = std::env::var("CPR_AGY_BARE429_SAMPLE_DIR")
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
            .map(PathBuf::from);
        let sample_capture_max = usize::try_from(parse_u64("CPR_AGY_BARE429_SAMPLE_MAX", 3))
            .unwrap_or(3)
            .min(16);
        Self {
            wire_compat: WireCompatOptions {
                force_upstream_sse: parse_bool("CPR_AGY_FORCE_UPSTREAM_SSE", false),
                normalize_wire_format: parse_bool("CPR_AGY_WIRE_COMPAT", false),
            },
            bare429_soft_avoid: Duration::from_millis(parse_u64(
                "CPR_AGY_BARE429_SOFT_AVOID_MS",
                0,
            )),
            account_pacing: Duration::from_millis(parse_u64("CPR_AGY_ACCOUNT_PACING_MS", 0)),
            sample_capture_dir,
            sample_capture_max,
            sample_capture_include_body: parse_bool("CPR_AGY_BARE429_SAMPLE_INCLUDE_BODY", false),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn prune_stale(map: &mut BTreeMap<ProviderAccountId, Instant>, now: Instant) {
    if map.len() > PACER_PRUNE_THRESHOLD {
        map.retain(|_, at| now.saturating_duration_since(*at) < PACER_STALE_AFTER);
    }
}

fn within(
    map: &Mutex<BTreeMap<ProviderAccountId, Instant>>,
    account: &ProviderAccountId,
    now: Instant,
    window: Duration,
) -> bool {
    !window.is_zero()
        && lock(map)
            .get(account)
            .is_some_and(|at| now.saturating_duration_since(*at) < window)
}

fn note(
    map: &Mutex<BTreeMap<ProviderAccountId, Instant>>,
    account: &ProviderAccountId,
    now: Instant,
) {
    let mut guard = lock(map);
    guard.insert(account.clone(), now);
    prune_stale(&mut guard, now);
}

struct AccountGate {
    gate: Arc<tokio::sync::Mutex<Option<Instant>>>,
    touched_at: Instant,
}

/// 单账号发送槽位预留凭证；仅在真正发起上游请求前提交，中途取消或失败自动释放且不推进时间槽
pub(crate) struct PacingReservation {
    guard: Option<tokio::sync::OwnedMutexGuard<Option<Instant>>>,
    pacing: Duration,
}

impl PacingReservation {
    pub(crate) const fn noop() -> Self {
        Self {
            guard: None,
            pacing: Duration::ZERO,
        }
    }

    pub(crate) fn commit(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            *guard = Some(Instant::now() + self.pacing);
        }
    }
}

/// 进程内账号节拍状态，只影响选号偏好与发送时机，从不熔断、冷却或停用账号
#[derive(Default)]
pub(crate) struct AccountPacer {
    last_selected_at: Mutex<BTreeMap<ProviderAccountId, Instant>>,
    last_bare_429_at: Mutex<BTreeMap<ProviderAccountId, Instant>>,
    gates: Mutex<BTreeMap<ProviderAccountId, AccountGate>>,
}

impl AccountPacer {
    /// 记录账号刚取得调度租约的时刻，供突发流量跨号分流
    pub(crate) fn note_selected(&self, account: &ProviderAccountId, now: Instant) {
        note(&self.last_selected_at, account, now);
    }

    /// 刚报过裸 429 或刚被派发过的账号本轮优先让位，调用方须在无其他候选时回退全量
    pub(crate) fn should_soft_defer(
        &self,
        account: &ProviderAccountId,
        now: Instant,
        soft_avoid_window: Duration,
        pacing_window: Duration,
    ) -> bool {
        self.is_soft_avoided(account, now, soft_avoid_window)
            || within(&self.last_selected_at, account, now, pacing_window)
    }

    pub(crate) fn is_soft_avoided(
        &self,
        account: &ProviderAccountId,
        now: Instant,
        window: Duration,
    ) -> bool {
        within(&self.last_bare_429_at, account, now, window)
    }

    pub(crate) fn record_bare_429(&self, account: &ProviderAccountId, now: Instant) {
        note(&self.last_bare_429_at, account, now);
    }

    /// 按账号 FIFO 串行获取发送门控并等待上一笔已提交发送的间隔到期；
    /// 在调用返回值的 `commit()` 前绝不推进 `next_allowed_at`，任意阶段取消或超时零槽位泄漏
    pub(crate) async fn wait_turn(
        &self,
        account: &ProviderAccountId,
        pacing: Duration,
        cancel: &CancellationToken,
        deadline: Deadline,
    ) -> Result<PacingReservation, ProviderError> {
        if pacing.is_zero() {
            return Ok(PacingReservation::noop());
        }
        let gate = self.account_gate(account);
        let guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(unsent(Kind::Cancelled)),
            () = deadline.wait() => return Err(unsent(Kind::Timeout)),
            guard = gate.lock_owned() => guard,
        };
        if let Some(target) = (*guard).filter(|at| *at > Instant::now()) {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(unsent(Kind::Cancelled)),
                () = deadline.wait() => return Err(unsent(Kind::Timeout)),
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(target)) => {}
            }
        }
        Ok(PacingReservation {
            guard: Some(guard),
            pacing,
        })
    }

    fn account_gate(
        &self,
        account: &ProviderAccountId,
    ) -> Arc<tokio::sync::Mutex<Option<Instant>>> {
        let now = Instant::now();
        let mut gates = lock(&self.gates);
        if gates.len() > PACER_PRUNE_THRESHOLD {
            gates.retain(|_, entry| {
                now.saturating_duration_since(entry.touched_at) < PACER_STALE_AFTER
                    || entry.gate.try_lock().is_err()
            });
        }
        let entry = gates.entry(account.clone()).or_insert_with(|| AccountGate {
            gate: Arc::new(tokio::sync::Mutex::new(None)),
            touched_at: now,
        });
        entry.touched_at = now;
        entry.gate.clone()
    }
}

/// 一次精确裸 429 的诊断事实；原文仅在显式开启时写入且写前抹去凭据
pub(crate) struct Bare429Sample<'a> {
    pub(crate) model: &'a str,
    pub(crate) account_id: &'a str,
    pub(crate) downstream_stream: bool,
    pub(crate) upstream_stream: bool,
    pub(crate) compat: WireCompatOptions,
    pub(crate) tenant_hash: &'a str,
    pub(crate) content_hmac: &'a str,
    pub(crate) upstream_status: Option<u16>,
    pub(crate) upstream_error: Option<&'a str>,
    pub(crate) inbound_body: &'a [u8],
    pub(crate) include_body: bool,
    /// 写盘前从整份样本中抹去的敏感字符串，例如本次请求使用的访问令牌
    pub(crate) redact: &'a [&'a str],
}

/// 有界、录满即停用的裸 429 本地诊断记录器
pub(crate) struct Bare429SampleCapture {
    dir: PathBuf,
    max_samples: usize,
    captured_count: AtomicUsize,
    seen_hmacs: Mutex<BTreeSet<String>>,
}

impl Bare429SampleCapture {
    pub(crate) fn from_policy(policy: &RuntimeTuningPolicy) -> Option<Arc<Self>> {
        let dir = policy.sample_capture_dir.clone()?;
        if policy.sample_capture_max == 0 {
            return None;
        }
        Some(Arc::new(Self {
            dir,
            max_samples: policy.sample_capture_max,
            captured_count: AtomicUsize::new(0),
            seen_hmacs: Mutex::new(BTreeSet::new()),
        }))
    }

    /// 先做 O(1) 配额与去重预占，仅在命中采集名额时才构造结构摘要并异步落盘
    pub(crate) fn try_capture(
        self: &Arc<Self>,
        sample: &Bare429Sample<'_>,
        build_summary: impl FnOnce() -> String,
    ) {
        if sample.inbound_body.len() > SAMPLE_MAX_INBOUND_BYTES {
            return;
        }
        let Some(slot) = self.reserve(sample.content_hmac) else {
            return;
        };
        let summary_json = build_summary();
        let Some(payload) = render(sample, &summary_json) else {
            return;
        };
        let file_name = format!(
            "sample-{slot:02}-{}-{}.json",
            unix_seconds(),
            hmac_prefix(sample.content_hmac)
        );
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            let _ = write_atomically(&dir, &file_name, &payload);
        });
    }

    // 录满后 O(1) 返回；同一内容指纹只占用一个名额
    fn reserve(&self, content_hmac: &str) -> Option<usize> {
        if self.captured_count.load(Ordering::Acquire) >= self.max_samples {
            return None;
        }
        let mut seen = lock(&self.seen_hmacs);
        if seen.contains(content_hmac) {
            return None;
        }
        let slot = self
            .captured_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < self.max_samples).then_some(count + 1)
            })
            .ok()?;
        seen.insert(content_hmac.to_owned());
        Some(slot)
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn hmac_prefix(content_hmac: &str) -> String {
    content_hmac
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(16)
        .collect()
}

fn render(sample: &Bare429Sample<'_>, summary_json: &str) -> Option<Vec<u8>> {
    let summary = serde_json::from_str::<Value>(summary_json).unwrap_or(Value::Null);
    let mut document = json!({
        "ts": unix_seconds(),
        "model": sample.model,
        "account_id": sample.account_id,
        "downstream_stream": sample.downstream_stream,
        "upstream_stream": sample.upstream_stream,
        "force_upstream_sse": sample.compat.force_upstream_sse,
        "normalize_wire_format": sample.compat.normalize_wire_format,
        "tenant_hash": sample.tenant_hash,
        "content_hmac": sample.content_hmac,
        "upstream_status": sample.upstream_status,
        "upstream_error": sample.upstream_error,
        "structural_summary": summary,
    });
    if sample.include_body
        && let Some(obj) = document.as_object_mut()
    {
        let inbound_body =
            serde_json::from_slice::<Value>(sample.inbound_body).unwrap_or_else(|_| {
                let end = sample.inbound_body.len().min(SAMPLE_TEXT_PREFIX_BYTES);
                Value::String(String::from_utf8_lossy(&sample.inbound_body[..end]).into_owned())
            });
        obj.insert("inbound_body".to_owned(), inbound_body);
    }
    let mut text = serde_json::to_string_pretty(&document).ok()?;
    for secret in sample.redact.iter().filter(|secret| !secret.is_empty()) {
        if text.contains(secret) {
            text = text.replace(secret, SAMPLE_REDACTED);
        }
    }
    Some(text.into_bytes())
}

// 先写同目录临时文件并落盘，再原子改名；仅对新建目录设置 0700，绝不修改既有父目录权限
fn write_atomically(dir: &Path, file_name: &str, payload: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    let existed = dir.exists();
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let temporary = dir.join(format!(".{file_name}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(payload)?;
        file.sync_all()
    });
    let result = written.and_then(|()| std::fs::rename(&temporary, dir.join(file_name)));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}
