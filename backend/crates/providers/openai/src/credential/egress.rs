//! OpenAI 的账号级出口选择、租约分配与失败归因合同

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, hash_map::RandomState},
    fmt,
    hash::BuildHasher,
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, TryLockError, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use gateway_core::{
    account::{
        AccountConcurrency, EgressMember, OutboundProxy, ProviderAccount, ProviderAccountId,
    },
    engine::{AttemptContext, ModelRequestId},
    error::{ProviderDiagnostic, ProviderError, ProviderErrorKind},
    provider_ports::{ProviderConcurrencyPool, ProviderLeaseMetadata},
    upstream::{ProxyEndpoint, UpstreamSendState},
};
use lru::LruCache;
use tokio::time::Instant;

use crate::transport::client::{CodexBackendClient, CodexClientError, account_egress_key};
pub use crate::transport::client::{
    EgressContinuationLocator, EgressContinuationState, EgressSendMarker, dial_proxy,
};
use crate::transport::tls::CustomCaError;

const SHARD_COUNT: usize = 64;
const PIN_LIMIT: usize = 1_000_000;
const STICKY_LIMIT: usize = 4096;
const IDLE_TTL: Duration = Duration::from_secs(30 * 60);
// 上游 WS 的 max_age_ms 必须不超过 60 分钟，避免续接连接比粘滞绑定活得更久
const DOWNSTREAM_STICKY_TTL: Duration = Duration::from_secs(60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(1);
const FULL_CLEANUP_INTERVAL: Duration = Duration::from_millis(10);
const CLEANUP_ACCOUNT_BATCH: usize = 32;
const CLEANUP_PIN_BATCH: usize = 2048;

/// 下游 WebSocket 与 HTTP 会话的粘滞身份属于不同的命名空间
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum EgressStickyKey<'a> {
    DownstreamWebSocket(&'a str),
    SessionAffinity(&'a str),
}

pub struct EgressHints<'a> {
    pub request_id: &'a ModelRequestId,
    pub sticky_key: Option<EgressStickyKey<'a>>,
    /// 已解析的上游响应 ID，精确续接标志来自共同的传输需求判定
    pub response_id: Option<&'a str>,
    pub exact_websocket_continuation: bool,
}

/// 租约独占在途占用，传输只共享本 attempt 的累计发送标记
#[derive(Debug)]
pub struct EgressAssignment {
    account_id: Option<Arc<ProviderAccountId>>,
    proxy: Option<OutboundProxy>,
    position: u16,
    endpoint: Option<ProxyEndpoint>,
    in_flight: Option<EgressInFlightGuard>,
    send_marker: EgressSendMarker,
}

impl EgressAssignment {
    #[must_use]
    pub fn primary(account: &ProviderAccount) -> Self {
        Self::new(Some(account.id()), 0, dial_proxy(account).cloned())
    }

    #[must_use]
    pub fn member(member: &EgressMember) -> Self {
        Self::new(None, member.position(), Some(member.proxy().clone()))
    }

    fn new(
        account_id: Option<&ProviderAccountId>,
        position: u16,
        proxy: Option<OutboundProxy>,
    ) -> Self {
        let endpoint = proxy
            .as_ref()
            .filter(|proxy| !proxy.is_blocked())
            .map(OutboundProxy::dial_endpoint);
        Self {
            account_id: account_id.cloned().map(Arc::new),
            proxy,
            position,
            endpoint,
            in_flight: None,
            send_marker: EgressSendMarker::default(),
        }
    }

    #[must_use]
    pub const fn proxy(&self) -> Option<&OutboundProxy> {
        self.proxy.as_ref()
    }

    #[must_use]
    pub const fn position(&self) -> u16 {
        self.position
    }

    #[must_use]
    pub const fn endpoint(&self) -> Option<&ProxyEndpoint> {
        self.endpoint.as_ref()
    }

    pub fn mark_possibly_sent(&self) {
        self.send_marker.mark();
    }

    #[must_use]
    pub fn possibly_sent(&self) -> bool {
        self.send_marker.is_marked()
    }

    /// 判断标记是否属于本份分配，借用已绑定的 client 前据此排除别处构建的 client
    #[must_use]
    pub fn owns_send_marker(&self, marker: &EgressSendMarker) -> bool {
        self.send_marker.is_same(marker)
    }

    fn belongs_to(&self, account: &ProviderAccount) -> bool {
        self.account_id.as_deref().map_or_else(
            || {
                account.egress().members.iter().any(|member| {
                    member.position() == self.position && Some(member.proxy()) == self.proxy()
                })
            },
            |account_id| account_id == account.id(),
        )
    }
}

impl CodexBackendClient {
    /// 复用同一账号 client 构建路径，并在传输间保留该 attempt 的发送标记
    pub fn for_account_egress(
        &self,
        account: &ProviderAccount,
        assignment: &EgressAssignment,
    ) -> Result<Self, CodexClientError> {
        if !assignment.belongs_to(account) {
            return Err(CustomCaError::ProxyConfiguration.into());
        }
        self.for_account_proxy(
            account,
            assignment.proxy(),
            Some(assignment.send_marker.clone()),
        )
    }
}

/// 失败处理使用实际拨号的代理，维护请求没有生成租约
#[derive(Debug, Clone, Copy)]
pub enum EgressUse<'a> {
    Lease(&'a EgressAssignment),
    Fixed(Option<&'a OutboundProxy>),
}

impl<'a> EgressUse<'a> {
    #[must_use]
    pub const fn proxy(self) -> Option<&'a OutboundProxy> {
        match self {
            Self::Lease(assignment) => assignment.proxy(),
            Self::Fixed(proxy) => proxy,
        }
    }
}

#[non_exhaustive]
pub struct EgressPlanner {
    shards: [Arc<Mutex<ShardState>>; SHARD_COUNT],
    account_shard: RandomState,
    pin_count: AtomicUsize,
    cleanup: Mutex<Cleanup>,
}

impl fmt::Debug for EgressPlanner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EgressPlanner")
            .finish_non_exhaustive()
    }
}

impl Default for EgressPlanner {
    fn default() -> Self {
        Self::new()
    }
}

impl EgressPlanner {
    #[must_use]
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Arc::default()),
            account_shard: RandomState::new(),
            pin_count: AtomicUsize::new(0),
            cleanup: Mutex::new(Cleanup {
                next: Instant::now(),
                shard: 0,
                account_after: None,
            }),
        }
    }

    /// 选号和传输反馈共用本进程的出口状态与钉住容量
    #[must_use]
    pub fn shared() -> &'static Self {
        static PLANNER: LazyLock<EgressPlanner> = LazyLock::new(EgressPlanner::new);
        &PLANNER
    }

    /// 接收租约的并发池与上限，尝试上下文提供排除端点匹配及请求截止时间
    pub fn select(
        &self,
        account: &ProviderAccount,
        capacity: (ProviderConcurrencyPool, AccountConcurrency),
        hints: &EgressHints<'_>,
        attempt: &AttemptContext,
        locator: Option<&dyn EgressContinuationLocator>,
    ) -> Result<EgressAssignment, Box<ProviderError>> {
        if hints.request_id != attempt.request_id() {
            return Err(Box::new(egress_error(
                ProviderErrorKind::ProviderInfrastructureUnavailable,
                "egress_request_mismatch",
            )));
        }
        let now = Instant::now();
        self.reap(now);
        let shard = self.shard(account.id());
        if !account.egress().declared {
            return self.select_legacy(account, hints, attempt, capacity.0, shard, now);
        }
        let routes: Vec<_> = routes(account).collect();
        if routes.is_empty() {
            let mut state = lock(shard);
            self.reap_idle_account(&mut state, account.id(), now);
            if let Some(account_state) = state.accounts.get_mut(account.id()) {
                account_state.update_routes(&routes);
            }
            return Err(pool_unavailable());
        }

        // 定位器查询连接池，不与分片锁嵌套
        let owner = if hints.exact_websocket_continuation {
            hints.response_id.and_then(|response_id| {
                locator?.continuation_owner(account.id().as_str(), response_id)
            })
        } else {
            None
        };
        let preserve_sticky = match hints.sticky_key {
            Some(EgressStickyKey::DownstreamWebSocket(id)) => locator.is_some_and(|locator| {
                locator.downstream_has_continuation_state(account.id().as_str(), id)
            }),
            _ => false,
        };
        let owner_state = owner.as_ref().map(|(_, state)| *state);
        let owner = owner
            .map(|(key, _)| {
                routes
                    .iter()
                    .find(|route| account_egress_key(account, Some(route.proxy)) == key)
                    .ok_or_else(continuation_unavailable)
            })
            .transpose()?;
        let sticky_key = hints.sticky_key.map(StickyKey::from);
        let diagnostic = attempt.account_eligibility().bypasses_local_eligibility();

        let mut state = lock(shard);
        let now = Instant::now();
        let check_cooldown_at = (!diagnostic).then_some(now);
        let legacy_overflow = state.legacy_overflow;
        self.reap_idle_account(&mut state, account.id(), now);
        let account_state = state
            .accounts
            .entry(account.id().clone())
            .or_insert_with(|| AccountState::new(now));
        account_state.update_routes(&routes);
        account_state.expire_sticky(now);

        let pin = account_state.pins.get(hints.request_id);
        // 满表时无组请求仍走主出口，同分片无法证明早于溢出的请求从未发送
        if pin.is_none()
            && (self.pin_count.load(Ordering::Relaxed) == PIN_LIMIT
                || legacy_overflow.is_some_and(|at| attempt.timing_started_at() <= at))
        {
            return Err(pin_capacity());
        }
        let pinned_route = match pin {
            Some(pin) if pin.primary_changed => return Err(pinned_unavailable()),
            Some(pin) if !pin.can_change_endpoint() => Some(
                routes
                    .iter()
                    .find(|route| pin.endpoint.as_ref() == Some(route.endpoint.as_ref()))
                    .ok_or_else(|| {
                        owner.map_or_else(pinned_unavailable, |_| continuation_unavailable())
                    })?,
            ),
            _ => None,
        };
        let forced_route = if let Some(owner) = owner {
            if pinned_route.is_some_and(|route| route.endpoint != owner.endpoint)
                || !owner.is_available(account_state, pin, attempt, None)
            {
                return Err(continuation_unavailable());
            }
            Some(owner)
        } else if let Some(route) = pinned_route {
            if !route.is_available(account_state, pin, attempt, check_cooldown_at) {
                return Err(pinned_unavailable());
            }
            Some(route)
        } else {
            None
        };

        let Choice {
            route,
            migrated,
            rebound,
            cursor,
        } = match forced_route {
            Some(route) => Choice::stay(route),
            None => {
                let eligible: Vec<_> = routes
                    .iter()
                    .filter(|route| {
                        route.is_available(account_state, pin, attempt, check_cooldown_at)
                    })
                    .collect();
                account_state.choose(
                    &eligible,
                    capacity,
                    sticky_key.as_ref(),
                    preserve_sticky,
                    now,
                )?
            }
        };
        let assignment = EgressAssignment::new(
            Some(account.id()),
            route.position,
            Some(route.proxy.clone()),
        );
        let assignment = self.register(
            assignment,
            &mut state,
            Registration {
                account,
                attempt,
                request_id: hints.request_id,
                pool: capacity.0,
                shard,
                reuses_owner: owner.is_some(),
            },
        )?;
        let account_state = state
            .accounts
            .get_mut(account.id())
            .expect("registered account");
        if let Some(cursor) = cursor {
            account_state.cursor = cursor;
        }
        if let Some(key) = sticky_key
            && !(key.is_downstream() && owner_state == Some(EgressContinuationState::Lost))
        {
            // 仅接手存活的续接连接时，下游后续新链跟随该连接所在的出口
            let live_handoff =
                key.is_downstream() && owner_state == Some(EgressContinuationState::Live);
            let keep_existing = forced_route.is_some() && !live_handoff;
            account_state.bind_sticky(key, route.endpoint.as_ref(), keep_existing, now);
        }
        let trace = attempt.trace();
        let counts = trace.is_enabled().then(|| {
            routes
                .iter()
                .map(|route| {
                    let in_flight = account_state
                        .endpoint(Some(&route.endpoint))
                        .map_or([0; 2], |endpoint| endpoint.in_flight);
                    (route.position, in_flight)
                })
                .collect::<Vec<_>>()
        });
        drop(state);
        if rebound {
            trace.record(
                "egress.sticky_rebound",
                serde_json::json!({"position": assignment.position()}),
            );
        }
        if let Some(counts) = counts {
            let in_flight: Vec<_> = counts.into_iter().map(|(position, [shared, reserved])| {
                serde_json::json!({"position": position, "shared": shared, "reserved": reserved})
            }).collect();
            trace.record(
                "egress.selected",
                serde_json::json!({
                    "position": assignment.position(), "migrated": migrated, "inFlight": in_flight,
                }),
            );
        }
        Ok(assignment)
    }

    /// 只接收代理 TCP 拨号不可达，每份分配只结算一次，发送事实按请求和账号累计
    /// 调用前，本 attempt 的所有发送路径必须已结束，包括同一 attempt 的传输回落
    pub fn record_unreachable(
        &self,
        account: &ProviderAccount,
        request_id: Option<&ModelRequestId>,
        egress: EgressUse<'_>,
    ) {
        let shard = self.shard(account.id());
        let now = Instant::now();
        self.reap(now);
        match egress {
            EgressUse::Lease(assignment) => {
                let Some(guard) = assignment.in_flight.as_ref().filter(|guard| {
                    guard.account_id.as_ref() == account.id()
                        && request_id == Some(&guard.request_id)
                        && Arc::ptr_eq(shard, &guard.shard)
                }) else {
                    return;
                };
                let Some(endpoint) = assignment.endpoint() else {
                    return;
                };
                let mut state = lock(shard);
                let now = Instant::now();
                if guard.unreachable.swap(true, Ordering::Relaxed) {
                    return;
                }
                let account_state = state
                    .accounts
                    .get_mut(account.id())
                    .expect("active account");
                let pin = account_state
                    .pins
                    .get_mut(&guard.request_id)
                    .expect("active pin");
                pin.finish_attempt(assignment.possibly_sent());
                if !pin.failed.contains(endpoint) {
                    pin.failed.push(endpoint.clone());
                }
                let endpoint_state = account_state
                    .endpoint_mut(Some(endpoint))
                    .expect("active endpoint");
                // 同一批拨号只由首个反馈推进冷却，迟到失败仍记录本请求的失败端点
                if endpoint_state.epoch == guard.epoch {
                    endpoint_state.fail(now);
                }
                account_state.last_used = now;
            }
            EgressUse::Fixed(Some(proxy)) if account.egress().declared && !proxy.is_blocked() => {
                let endpoint = proxy.dial_endpoint();
                let routes: Vec<_> = routes(account).collect();
                if !routes
                    .first()
                    .is_some_and(|primary| *primary.endpoint == endpoint)
                {
                    return;
                }
                let mut state = lock(shard);
                let now = Instant::now();
                self.reap_idle_account(&mut state, account.id(), now);
                let account_state = state
                    .accounts
                    .entry(account.id().clone())
                    .or_insert_with(|| AccountState::new(now));
                account_state.update_routes(&routes);
                account_state.track_endpoint(Some(&endpoint)).fail(now);
                account_state.last_used = now;
            }
            EgressUse::Fixed(_) => {}
        }
    }

    /// 成功反馈按租约代次结算，复用已定位的续接连接不构成拨号恢复证据
    pub fn record_success(&self, account: &ProviderAccount, assignment: &EgressAssignment) {
        let shard = self.shard(account.id());
        let Some(guard) = assignment.in_flight.as_ref().filter(|guard| {
            guard.account_id.as_ref() == account.id() && Arc::ptr_eq(shard, &guard.shard)
        }) else {
            return;
        };
        let mut state = lock(shard);
        let account_state = state
            .accounts
            .get_mut(account.id())
            .expect("active account");
        let endpoint_state = account_state
            .endpoint_mut(assignment.endpoint())
            .expect("active endpoint");
        if !guard.reuses_owner && endpoint_state.epoch == guard.epoch {
            endpoint_state.failed_dials = 0;
            endpoint_state.cooldown_until = None;
        }
        account_state.last_used = Instant::now();
    }

    /// 账号在本进程保留的钉住数和粘滞条目数，账号状态已回收时为空
    /// 只供资源回收测试观察，不参与调度
    #[doc(hidden)]
    #[must_use]
    pub fn retained_state(&self, account: &ProviderAccountId) -> Option<(usize, usize)> {
        let state = lock(self.shard(account));
        state
            .accounts
            .get(account)
            .map(|account| (account.pins.len(), account.sticky.len()))
    }

    /// 只读初筛按分片批量查看候选，精确续接在选定账号后核实连接归属
    pub(super) fn selection_exclusions<'a>(
        &self,
        accounts: impl Iterator<Item = &'a ProviderAccount>,
        attempt: &AttemptContext,
        possible_owner: Option<&ProviderAccountId>,
    ) -> HashMap<&'a ProviderAccountId, Option<Instant>> {
        let diagnostic = attempt.account_eligibility().bypasses_local_eligibility();
        let mut by_shard: [_; SHARD_COUNT] = std::array::from_fn(|_| Vec::new());
        let mut excluded = HashMap::new();
        for account in accounts {
            if account.egress_blocked() {
                excluded.insert(account.id(), None);
            } else if account.egress().declared {
                by_shard[self.shard_index(account.id())].push(account);
            } else if !diagnostic && attempt.excludes_proxy(account.outbound_proxy()) {
                excluded.insert(account.id(), None);
            }
        }
        for (shard, accounts) in self.shards.iter().zip(by_shard) {
            if accounts.is_empty() {
                continue;
            }
            let state = lock(shard);
            let now = Instant::now();
            for account in accounts {
                let check_cooldown_at =
                    (!diagnostic && possible_owner != Some(account.id())).then_some(now);
                let availability = account_availability(
                    account,
                    state.accounts.get(account.id()),
                    attempt,
                    check_cooldown_at,
                );
                match availability {
                    RouteAvailability::Ready => {}
                    RouteAvailability::Excluded => {
                        excluded.insert(account.id(), None);
                    }
                    RouteAvailability::CoolingDown(until) => {
                        excluded.insert(account.id(), Some(until));
                    }
                }
            }
        }
        excluded
    }

    fn shard_index(&self, account: &ProviderAccountId) -> usize {
        (self.account_shard.hash_one(account) % SHARD_COUNT as u64) as usize
    }

    fn shard(&self, account: &ProviderAccountId) -> &Arc<Mutex<ShardState>> {
        &self.shards[self.shard_index(account)]
    }

    fn select_legacy(
        &self,
        account: &ProviderAccount,
        hints: &EgressHints<'_>,
        attempt: &AttemptContext,
        pool: ProviderConcurrencyPool,
        shard: &Arc<Mutex<ShardState>>,
        now: Instant,
    ) -> Result<EgressAssignment, Box<ProviderError>> {
        let assignment = EgressAssignment::primary(account);
        let mut state = lock(shard);
        self.reap_idle_account(&mut state, account.id(), now);
        let account_state = state
            .accounts
            .entry(account.id().clone())
            .or_insert_with(|| AccountState::new(now));
        let pin = account_state.pins.get(hints.request_id);
        if pin.is_some_and(|pin| pin.grouped && pin.endpoint.as_ref() != assignment.endpoint()) {
            return Err(pinned_unavailable());
        }
        account_state.update_endpoints(|endpoint| endpoint == assignment.endpoint());
        let assignment = self.register(
            assignment,
            &mut state,
            Registration {
                account,
                attempt,
                request_id: hints.request_id,
                pool,
                shard,
                reuses_owner: false,
            },
        )?;
        if let (Some(EgressStickyKey::DownstreamWebSocket(id)), Some(endpoint)) =
            (hints.sticky_key, assignment.endpoint())
        {
            let account_state = state
                .accounts
                .get_mut(account.id())
                .expect("selected account");
            account_state.bind_sticky(
                StickyKey::DownstreamWebSocket(id.to_owned()),
                endpoint,
                false,
                now,
            );
            account_state.last_used = now;
        }
        Ok(assignment)
    }

    fn reserve_pin(&self) -> bool {
        self.pin_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < PIN_LIMIT).then_some(count + 1)
            })
            .is_ok()
    }

    fn register(
        &self,
        mut assignment: EgressAssignment,
        shard_state: &mut ShardState,
        registration: Registration<'_>,
    ) -> Result<EgressAssignment, Box<ProviderError>> {
        let Registration {
            account,
            attempt,
            request_id,
            pool,
            shard,
            reuses_owner,
        } = registration;
        let account_id = account.id();
        let grouped = account.egress().declared;
        let Some(metadata) = attempt.lease_metadata() else {
            // 直接调用 Provider 的旧路径可以使用主出口，只有带有请求生命周期的调用才能登记钉住
            return if grouped {
                Err(Box::new(egress_error(
                    ProviderErrorKind::ProviderInfrastructureUnavailable,
                    "egress_pin_metadata_missing",
                )))
            } else {
                Ok(assignment)
            };
        };
        let possibly_sent = shard_state
            .legacy_overflow
            .is_some_and(|at| attempt.timing_started_at() <= at);
        let state = shard_state
            .accounts
            .get_mut(account_id)
            .expect("selected account");
        let pin = match state.pins.entry(request_id.clone()) {
            std::collections::btree_map::Entry::Occupied(pin) => pin.into_mut(),
            std::collections::btree_map::Entry::Vacant(pin) if self.reserve_pin() => {
                pin.insert(RequestPin::new(
                    assignment.endpoint.clone(),
                    attempt.deadline().at(),
                    &metadata,
                    possibly_sent,
                ))
            }
            std::collections::btree_map::Entry::Vacant(_) if grouped => {
                return Err(pin_capacity());
            }
            std::collections::btree_map::Entry::Vacant(_) => {
                shard_state.legacy_overflow = Some(std::time::Instant::now());
                return Ok(assignment);
            }
        };
        if pin.endpoint != assignment.endpoint {
            if grouped {
                debug_assert!(pin.can_change_endpoint());
                pin.endpoint.clone_from(&assignment.endpoint);
            } else {
                pin.primary_changed = true;
            }
        }
        pin.grouped |= grouped;
        pin.active += 1;
        pin.pending += 1;
        state.last_used = Instant::now();
        let endpoint = state.track_endpoint(assignment.endpoint());
        endpoint.in_flight[pool_index(pool)] += 1;
        assignment.in_flight = Some(EgressInFlightGuard {
            shard: Arc::clone(shard),
            account_id: Arc::clone(assignment.account_id.as_ref().expect("assigned account")),
            request_id: request_id.clone(),
            endpoint: assignment.endpoint.clone(),
            pool,
            epoch: endpoint.epoch,
            reuses_owner,
            send_marker: assignment.send_marker.clone(),
            unreachable: AtomicBool::new(false),
        });
        Ok(assignment)
    }

    fn reap(&self, now: Instant) {
        let mut cleanup = match self.cleanup.try_lock() {
            Ok(cleanup) => cleanup,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if now < cleanup.next {
            return;
        }
        // 满表或本轮预算用完时加快轮询，仍从断点继续清扫
        let was_full = self.pin_count.load(Ordering::Relaxed) == PIN_LIMIT;
        let mut shard = lock(&self.shards[cleanup.shard]);
        let wall_time = SystemTime::now();
        let mut pin_budget = CLEANUP_PIN_BATCH;
        let mut finished_shard = false;
        for _ in 0..CLEANUP_ACCOUNT_BATCH {
            let bound = cleanup.account_after.as_ref().map_or(Unbounded, Excluded);
            let Some((id, account)) = shard.accounts.range_mut((bound, Unbounded)).next() else {
                cleanup.account_after = None;
                cleanup.shard = (cleanup.shard + 1) % SHARD_COUNT;
                finished_shard = true;
                break;
            };
            account.expire_sticky(now);
            let visited = self.reap_pins(account, wall_time, pin_budget);
            if visited == pin_budget {
                break;
            }
            pin_budget -= visited;
            let id = id.clone();
            if account.pins.is_empty() && account.is_idle(now) {
                shard.accounts.remove(&id);
            }
            cleanup.account_after = Some(id);
        }
        cleanup.next = now
            + if was_full || !finished_shard {
                FULL_CLEANUP_INTERVAL
            } else {
                CLEANUP_INTERVAL
            };
    }

    fn reap_pins(&self, account: &mut AccountState, now: SystemTime, limit: usize) -> usize {
        let bound = account.pin_after.as_ref().map_or(Unbounded, Excluded);
        let mut last = None;
        let mut visited = 0;
        let mut expired = Vec::new();
        for (id, pin) in account.pins.range((bound, Unbounded)).take(limit) {
            visited += 1;
            last = Some(id);
            if pin.active == 0 && pin.expired(now) {
                expired.push(id.clone());
            }
        }
        account.pin_after = if visited == limit {
            last.cloned()
        } else {
            None
        };
        for id in &expired {
            account.pins.remove(id);
        }
        self.pin_count.fetch_sub(expired.len(), Ordering::Relaxed);
        visited
    }

    fn reap_idle_account(&self, shard: &mut ShardState, id: &ProviderAccountId, now: Instant) {
        let Some(account) = shard
            .accounts
            .get_mut(id)
            .filter(|account| account.is_idle(now))
        else {
            return;
        };
        // 账号重新活跃时立即兑现空闲期限，无需等轮到本分片的清扫
        self.reap_pins(account, SystemTime::now(), CLEANUP_PIN_BATCH);
        if account.pins.is_empty() {
            shard.accounts.remove(id);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Cleanup {
    next: Instant,
    shard: usize,
    account_after: Option<ProviderAccountId>,
}

#[derive(Default)]
struct ShardState {
    accounts: BTreeMap<ProviderAccountId, AccountState>,
    legacy_overflow: Option<std::time::Instant>,
}

struct Registration<'a> {
    account: &'a ProviderAccount,
    attempt: &'a AttemptContext,
    request_id: &'a ModelRequestId,
    pool: ProviderConcurrencyPool,
    shard: &'a Arc<Mutex<ShardState>>,
    reuses_owner: bool,
}

struct AccountState {
    endpoints: Vec<EndpointState>,
    pins: BTreeMap<ModelRequestId, RequestPin>,
    pin_after: Option<ModelRequestId>,
    sticky: LruCache<StickyKey, StickyBinding>,
    last_used: Instant,
    cursor: usize,
}

struct Choice<'a> {
    route: &'a Route<'a>,
    migrated: bool,
    rebound: bool,
    cursor: Option<usize>,
}

impl<'a> Choice<'a> {
    fn stay(route: &'a Route<'a>) -> Self {
        Self {
            route,
            migrated: false,
            rebound: false,
            cursor: None,
        }
    }
}

impl AccountState {
    fn new(now: Instant) -> Self {
        Self {
            endpoints: Vec::new(),
            pins: BTreeMap::new(),
            pin_after: None,
            sticky: LruCache::unbounded(),
            last_used: now,
            cursor: 0,
        }
    }

    fn is_idle(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_used) >= IDLE_TTL
            && !self.endpoints.iter().any(EndpointState::is_in_flight)
            // 账号空闲回收时仍保留可能有存活上游连接的下游 WS 绑定
            && !self.sticky.iter().any(|(key, binding)| !binding.expired(key, now))
    }

    fn endpoint(&self, endpoint: Option<&ProxyEndpoint>) -> Option<&EndpointState> {
        self.endpoints
            .iter()
            .find(|state| state.endpoint.as_ref() == endpoint)
    }

    fn endpoint_mut(&mut self, endpoint: Option<&ProxyEndpoint>) -> Option<&mut EndpointState> {
        self.endpoints
            .iter_mut()
            .find(|state| state.endpoint.as_ref() == endpoint)
    }

    fn track_endpoint(&mut self, endpoint: Option<&ProxyEndpoint>) -> &mut EndpointState {
        if let Some(index) = self
            .endpoints
            .iter()
            .position(|state| state.endpoint.as_ref() == endpoint)
        {
            return &mut self.endpoints[index];
        }
        self.endpoints.push(EndpointState {
            endpoint: endpoint.cloned(),
            current: true,
            in_flight: [0; 2],
            epoch: 0,
            failed_dials: 0,
            cooldown_until: None,
        });
        self.endpoints.last_mut().expect("inserted endpoint")
    }

    fn update_endpoints(&mut self, contains: impl Fn(Option<&ProxyEndpoint>) -> bool) {
        self.endpoints.retain_mut(|state| {
            state.current = contains(state.endpoint.as_ref());
            state.current || state.is_in_flight()
        });
    }

    fn update_routes(&mut self, routes: &[Route<'_>]) {
        self.update_endpoints(|endpoint| {
            routes
                .iter()
                .any(|route| Some(route.endpoint.as_ref()) == endpoint)
        });
    }

    fn expire_sticky(&mut self, now: Instant) {
        // 混合 TTL 时，仍有效的尾项可能挡住较新的过期项，读取时也要检查 TTL
        while self
            .sticky
            .peek_lru()
            .is_some_and(|(key, binding)| binding.expired(key, now))
        {
            self.sticky.pop_lru();
        }
    }

    fn bind_sticky(
        &mut self,
        key: StickyKey,
        endpoint: &ProxyEndpoint,
        keep_existing: bool,
        now: Instant,
    ) {
        self.expire_sticky(now);
        if keep_existing
            && self
                .sticky
                .peek(&key)
                .is_some_and(|binding| !binding.expired(&key, now) && binding.endpoint != *endpoint)
        {
            return;
        }
        self.sticky.put(
            key,
            StickyBinding {
                endpoint: endpoint.clone(),
                used_at: now,
            },
        );
        if self.sticky.len() > STICKY_LIMIT {
            self.sticky.pop_lru();
        }
    }

    fn choose<'a>(
        &self,
        eligible: &[&'a Route<'a>],
        (pool, limit): (ProviderConcurrencyPool, AccountConcurrency),
        sticky: Option<&StickyKey>,
        preserve_sticky: bool,
        now: Instant,
    ) -> Result<Choice<'a>, Box<ProviderError>> {
        if eligible.is_empty() {
            return Err(pool_unavailable());
        }
        let previous = sticky.and_then(|key| {
            self.sticky
                .peek(key)
                .filter(|binding| !binding.expired(key, now))
        });
        let bound = previous.and_then(|binding| {
            eligible
                .iter()
                .copied()
                .find(|route| *route.endpoint == binding.endpoint)
        });
        if preserve_sticky && let Some(route) = bound {
            return Ok(Choice::stay(route));
        }

        let cap = limit.limit().map_or(usize::MAX, |limit| {
            (limit.get() as usize).div_ceil(eligible.len())
        });
        let inflight = |route: &Route<'_>| {
            self.endpoint(Some(&route.endpoint))
                .map_or(0, |state| state.in_flight[pool_index(pool)])
        };
        if let Some(route) = bound.filter(|route| inflight(route) < cap) {
            return Ok(Choice::stay(route));
        }
        let (index, target) = (0..eligible.len())
            .map(|offset| (self.cursor + offset) % eligible.len())
            .map(|index| (index, eligible[index]))
            .min_by_key(|(_, route)| inflight(route))
            .expect("nonempty eligible routes");
        let delta = if cap >= 3 { 2 } else { 1 };
        if let Some(route) = bound.filter(|_| inflight(target) > cap - delta) {
            return Ok(Choice::stay(route));
        }
        let migrated = previous.is_some_and(|binding| binding.endpoint != *target.endpoint);
        let rebound = bound.is_none() && preserve_sticky;
        Ok(Choice {
            route: target,
            migrated,
            rebound,
            cursor: Some((index + 1) % eligible.len()),
        })
    }
}

struct Route<'a> {
    position: u16,
    proxy: &'a OutboundProxy,
    endpoint: Cow<'a, ProxyEndpoint>,
}

enum RouteAvailability {
    Ready,
    Excluded,
    CoolingDown(Instant),
}

impl Route<'_> {
    fn availability(
        &self,
        account: Option<&AccountState>,
        pin: Option<&RequestPin>,
        attempt: &AttemptContext,
        check_cooldown_at: Option<Instant>,
    ) -> RouteAvailability {
        if attempt.excludes_proxy(Some(self.proxy))
            || pin.is_some_and(|pin| pin.failed.contains(self.endpoint.as_ref()))
        {
            return RouteAvailability::Excluded;
        }
        let cooldown = check_cooldown_at.and_then(|now| {
            account?
                .endpoint(Some(&self.endpoint))?
                .cooldown_until
                .filter(|until| now < *until)
        });
        cooldown.map_or(RouteAvailability::Ready, RouteAvailability::CoolingDown)
    }

    fn is_available(
        &self,
        account: &AccountState,
        pin: Option<&RequestPin>,
        attempt: &AttemptContext,
        check_cooldown_at: Option<Instant>,
    ) -> bool {
        matches!(
            self.availability(Some(account), pin, attempt, check_cooldown_at),
            RouteAvailability::Ready
        )
    }
}

fn account_availability(
    account: &ProviderAccount,
    state: Option<&AccountState>,
    attempt: &AttemptContext,
    check_cooldown_at: Option<Instant>,
) -> RouteAvailability {
    let pin = state.and_then(|state| state.pins.get(attempt.request_id()));
    if pin.is_some_and(|pin| pin.primary_changed) {
        return RouteAvailability::Excluded;
    }
    let pinned = pin.filter(|pin| !pin.can_change_endpoint());
    let mut earliest: Option<Instant> = None;
    for route in routes(account) {
        if pinned.is_some_and(|pin| pin.endpoint.as_ref() != Some(route.endpoint.as_ref())) {
            continue;
        }
        match route.availability(state, pin, attempt, check_cooldown_at) {
            RouteAvailability::Ready => return RouteAvailability::Ready,
            RouteAvailability::Excluded => {}
            RouteAvailability::CoolingDown(until) => {
                earliest = Some(earliest.map_or(until, |previous| previous.min(until)));
            }
        }
    }
    earliest.map_or(RouteAvailability::Excluded, RouteAvailability::CoolingDown)
}

fn routes(account: &ProviderAccount) -> impl Iterator<Item = Route<'_>> {
    let primary = dial_proxy(account).filter(|proxy| !proxy.is_blocked());
    primary.into_iter().flat_map(|proxy| {
        std::iter::once(Route {
            position: 0,
            proxy,
            endpoint: Cow::Owned(proxy.dial_endpoint()),
        })
        .chain(
            account
                .egress()
                .members
                .iter()
                .filter(|member| !member.proxy().is_blocked())
                .map(|member| Route {
                    position: member.position(),
                    proxy: member.proxy(),
                    endpoint: Cow::Borrowed(member.endpoint()),
                }),
        )
    })
}

#[derive(PartialEq, Eq, Hash)]
enum StickyKey {
    DownstreamWebSocket(String),
    SessionAffinity(String),
}

impl StickyKey {
    fn is_downstream(&self) -> bool {
        matches!(self, Self::DownstreamWebSocket(_))
    }
}

impl From<EgressStickyKey<'_>> for StickyKey {
    fn from(key: EgressStickyKey<'_>) -> Self {
        match key {
            EgressStickyKey::DownstreamWebSocket(id) => Self::DownstreamWebSocket(id.to_owned()),
            EgressStickyKey::SessionAffinity(id) => Self::SessionAffinity(id.to_owned()),
        }
    }
}

struct StickyBinding {
    endpoint: ProxyEndpoint,
    used_at: Instant,
}

impl StickyBinding {
    fn expired(&self, key: &StickyKey, now: Instant) -> bool {
        let ttl = if key.is_downstream() {
            DOWNSTREAM_STICKY_TTL
        } else {
            IDLE_TTL
        };
        now.saturating_duration_since(self.used_at) >= ttl
    }
}

struct RequestPin {
    endpoint: Option<ProxyEndpoint>,
    failed: Vec<ProxyEndpoint>,
    active: usize,
    pending: usize,
    sent: bool,
    grouped: bool,
    primary_changed: bool,
    deadline: Option<SystemTime>,
    owner: Weak<ProviderLeaseMetadata>,
}

impl RequestPin {
    fn new(
        endpoint: Option<ProxyEndpoint>,
        deadline: Option<SystemTime>,
        owner: &Arc<ProviderLeaseMetadata>,
        sent: bool,
    ) -> Self {
        Self {
            endpoint,
            failed: Vec::new(),
            active: 0,
            pending: 0,
            sent,
            grouped: false,
            primary_changed: false,
            deadline,
            // coordinator 持有元数据直至请求结束，覆盖默认没有总截止时间的请求
            owner: Arc::downgrade(owner),
        }
    }

    fn expired(&self, now: SystemTime) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline) || self.owner.strong_count() == 0
    }

    fn can_change_endpoint(&self) -> bool {
        !self.sent
            && self.pending == 0
            && self
                .endpoint
                .as_ref()
                .is_some_and(|endpoint| self.failed.contains(endpoint))
    }

    fn finish_attempt(&mut self, possibly_sent: bool) {
        self.sent |= possibly_sent;
        self.pending -= 1;
    }
}

struct EndpointState {
    endpoint: Option<ProxyEndpoint>,
    current: bool,
    in_flight: [usize; 2],
    epoch: u64,
    failed_dials: u32,
    cooldown_until: Option<Instant>,
}

impl EndpointState {
    fn is_in_flight(&self) -> bool {
        self.in_flight != [0; 2]
    }

    fn fail(&mut self, now: Instant) {
        let seconds = (30_u64 << self.failed_dials.min(5)).min(600);
        self.failed_dials = self.failed_dials.saturating_add(1);
        self.cooldown_until = Some(now + Duration::from_secs(seconds));
        self.epoch = self.epoch.wrapping_add(1);
    }
}

fn pool_index(pool: ProviderConcurrencyPool) -> usize {
    match pool {
        ProviderConcurrencyPool::Shared => 0,
        ProviderConcurrencyPool::Reserved => 1,
    }
}

struct EgressInFlightGuard {
    shard: Arc<Mutex<ShardState>>,
    account_id: Arc<ProviderAccountId>,
    request_id: ModelRequestId,
    endpoint: Option<ProxyEndpoint>,
    pool: ProviderConcurrencyPool,
    epoch: u64,
    reuses_owner: bool,
    send_marker: EgressSendMarker,
    unreachable: AtomicBool,
}

impl fmt::Debug for EgressInFlightGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EgressInFlightGuard")
            .finish_non_exhaustive()
    }
}

impl Drop for EgressInFlightGuard {
    fn drop(&mut self) {
        let mut shard = lock(&self.shard);
        let account = shard
            .accounts
            .get_mut(self.account_id.as_ref())
            .expect("active account");
        let pin = account.pins.get_mut(&self.request_id).expect("active pin");
        let sent = self.send_marker.is_marked();
        if *self.unreachable.get_mut() {
            pin.sent |= sent;
        } else {
            pin.finish_attempt(sent);
        }
        pin.active -= 1;
        let endpoint = account
            .endpoint_mut(self.endpoint.as_ref())
            .expect("active endpoint");
        endpoint.in_flight[pool_index(self.pool)] -= 1;
        if !endpoint.current && !endpoint.is_in_flight() {
            account
                .endpoints
                .retain(|state| state.current || state.is_in_flight());
        }
        account.last_used = Instant::now();
    }
}

fn egress_error(kind: ProviderErrorKind, code: &'static str) -> ProviderError {
    ProviderError::new(kind, UpstreamSendState::NotSent).with_diagnostic(
        ProviderDiagnostic::new("OpenAI egress is unavailable")
            .with_classification("prepare", code),
    )
}

fn pool_unavailable() -> Box<ProviderError> {
    // 与选号器的空候选分类相同，保留 coordinator 已记录的连接失败
    Box::new(egress_error(
        ProviderErrorKind::NoEligibleAccount,
        "egress_pool_unavailable",
    ))
}

fn pin_capacity() -> Box<ProviderError> {
    Box::new(egress_error(
        ProviderErrorKind::ProviderInfrastructureUnavailable,
        "egress_pin_capacity",
    ))
}

fn pinned_unavailable() -> Box<ProviderError> {
    Box::new(egress_error(
        ProviderErrorKind::ProviderInfrastructureUnavailable,
        "egress_pinned_unavailable",
    ))
}

fn continuation_unavailable() -> Box<ProviderError> {
    Box::new(ProviderError::responses_replay_required(
        "fresh_connection_required",
        UpstreamSendState::NotSent,
    ))
}
