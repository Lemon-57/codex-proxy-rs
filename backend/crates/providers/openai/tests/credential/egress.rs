//! 验证出口负载分布、续接归属、请求钉住与拨号反馈

use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime},
};

use gateway_core::{
    account::{
        AccountConcurrency, AccountSelectionPolicy, CredentialRevision, EgressGroup, EgressMember,
        OutboundProxy, ProviderAccount, ProviderAccountId, RotationStrategy,
    },
    diagnostics::TraceContext,
    engine::{AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext},
    error::{ContinuationRecoveryDisposition, ProviderError, ProviderErrorKind},
    lifecycle::{CancellationToken, Deadline},
    policy::ClientApiKeyId,
    provider_ports::{ProviderConcurrencyPool, ProviderLeaseMetadata},
    routing::ProviderKind,
    upstream::UpstreamSendState,
};
use provider_openai::{
    credential::egress::{
        EgressAssignment, EgressContinuationLocator, EgressContinuationState, EgressHints,
        EgressPlanner, EgressStickyKey, EgressUse,
    },
    transport::client::account_egress_key,
};
use tokio::sync::Barrier;
use tokio::time::advance;

fn proxy(position: u16) -> OutboundProxy {
    OutboundProxy::parse(&format!("http://127.0.0.1:{}/", 30000 + position)).unwrap()
}

fn account_with_id(id: &str, outlets: u16) -> ProviderAccount {
    ProviderAccount::new(
        ProviderAccountId::new(id).unwrap(),
        ProviderKind::new("openai").unwrap(),
        "fixture".into(),
        Some("fixture-user".into()),
        "oauth".into(),
        CredentialRevision::new(1).unwrap(),
        None,
    )
    .with_outbound_proxy(Some(proxy(0)))
    .with_egress(EgressGroup {
        declared: true,
        members: (1..outlets)
            .rev()
            .map(|position| EgressMember::new(position, proxy(position)))
            .collect(),
    })
}

fn account(outlets: u16) -> ProviderAccount {
    account_with_id("acct_egress", outlets)
}

fn attempt(request_number: usize) -> AttemptContext {
    let id = ModelRequestId::new(format!("req_egress_{request_number}")).unwrap();
    context(
        RequestAttemptContext::new(id, ClientApiKeyId::new("key_egress").unwrap()),
        1,
        None,
        CancellationToken::new(),
    )
}

fn context(
    request: RequestAttemptContext,
    index: u32,
    required: Option<ProviderAccountId>,
    cancellation: CancellationToken,
) -> AttemptContext {
    AttemptContext::new(
        request,
        NonZeroU32::new(index).unwrap(),
        Deadline::default(),
        AccountSelectionPolicy::new(RotationStrategy::RoundRobin, AccountConcurrency::Unlimited),
        AccountAttemptContext::new(Default::default(), required, None),
        None,
        cancellation,
    )
}

fn hints<'a>(
    attempt: &'a AttemptContext,
    sticky_key: Option<EgressStickyKey<'a>>,
) -> EgressHints<'a> {
    EgressHints {
        request_id: attempt.request_id(),
        sticky_key,
        response_id: None,
        exact_websocket_continuation: false,
    }
}

fn capacity(limit: u32) -> (ProviderConcurrencyPool, AccountConcurrency) {
    (
        ProviderConcurrencyPool::Shared,
        AccountConcurrency::new(limit),
    )
}

fn fresh(
    planner: &EgressPlanner,
    account: &ProviderAccount,
    limit: u32,
    request_number: usize,
    sticky: Option<&str>,
) -> EgressAssignment {
    let attempt = attempt(request_number);
    planner
        .select(
            account,
            capacity(limit),
            &hints(&attempt, sticky.map(EgressStickyKey::SessionAffinity)),
            &attempt,
            None,
        )
        .unwrap()
}

fn assert_unavailable(error: &ProviderError, code: &'static str) {
    let expected = if code == "egress_pool_unavailable" {
        ProviderErrorKind::NoEligibleAccount
    } else {
        ProviderErrorKind::ProviderInfrastructureUnavailable
    };
    assert_eq!(error.kind(), expected);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(error.diagnostic().unwrap().code(), Some(code));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_launches_balance_new_sessions_and_bind_one_sticky_session() {
    for (count, limit, same_sticky) in [(200, 200, false), (78, 100, false), (200, 1000, true)] {
        let planner = Arc::new(EgressPlanner::new());
        let account = Arc::new(account(5));
        let barrier = Arc::new(Barrier::new(count + 1));
        let mut tasks = Vec::new();
        for index in 0..count {
            let (planner, account, barrier) = (planner.clone(), account.clone(), barrier.clone());
            tasks.push(tokio::spawn(async move {
                let key = if same_sticky {
                    "shared".to_owned()
                } else {
                    index.to_string()
                };
                barrier.wait().await;
                fresh(&planner, &account, limit, index, Some(&key))
            }));
        }
        barrier.wait().await;
        let assignments = futures::future::join_all(tasks).await;
        let mut distribution = [0; 5];
        for assignment in assignments {
            distribution[usize::from(assignment.unwrap().position())] += 1;
        }
        if same_sticky {
            assert_eq!(
                distribution
                    .iter()
                    .filter(|&&inflight| inflight > 0)
                    .count(),
                1
            );
        } else {
            assert!(
                distribution.iter().max().unwrap() - distribution.iter().min().unwrap() <= 1,
                "{distribution:?}"
            );
        }
    }
}

#[test]
fn pro_capacity_one_balances_ten_outlets_and_migrates_to_an_empty_outlet() {
    let planner = EgressPlanner::new();
    let account = account(10);
    let mut assignments: Vec<_> = (0..10)
        .map(|index| fresh(&planner, &account, 10, index, Some(&index.to_string())))
        .collect();
    assert_eq!(
        assignments
            .iter()
            .map(EgressAssignment::position)
            .collect::<Vec<_>>(),
        (0..10).collect::<Vec<_>>()
    );
    drop(assignments.remove(7));
    let migrated = fresh(&planner, &account, 10, 10, Some("0"));
    assert_eq!(migrated.position(), 7);
}

#[test]
fn same_sticky_key_in_reserved_capacity_uses_its_own_inflight_counts() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let shared = fresh(&planner, &account, 2, 1, Some("guardian"));
    let guardian = attempt(2);
    let reserved = planner
        .select(
            &account,
            (
                ProviderConcurrencyPool::Reserved,
                AccountConcurrency::new(2),
            ),
            &hints(
                &guardian,
                Some(EgressStickyKey::SessionAffinity("guardian")),
            ),
            &guardian,
            None,
        )
        .unwrap();
    assert_eq!(reserved.position(), shared.position());
    assert_ne!(
        fresh(&planner, &account, 2, 3, Some("guardian")).position(),
        shared.position()
    );
}

struct Locator {
    owner: Option<(String, EgressContinuationState)>,
    downstream_has_state: bool,
}

impl EgressContinuationLocator for Locator {
    fn continuation_owner(
        &self,
        _account_id: &str,
        response_id: &str,
    ) -> Option<(String, EgressContinuationState)> {
        assert_eq!(response_id, "resp_egress");
        self.owner.clone()
    }

    fn downstream_has_continuation_state(&self, _account_id: &str, downstream_id: &str) -> bool {
        assert_eq!(downstream_id, "socket");
        self.downstream_has_state
    }
}

fn owner(account: &ProviderAccount, position: u16, state: EgressContinuationState) -> Locator {
    Locator {
        owner: Some((account_egress_key(account, Some(&proxy(position))), state)),
        downstream_has_state: false,
    }
}

fn exact<'a>(attempt: &'a AttemptContext, sticky: Option<EgressStickyKey<'a>>) -> EgressHints<'a> {
    EgressHints {
        response_id: Some("resp_egress"),
        exact_websocket_continuation: true,
        ..hints(attempt, sticky)
    }
}

#[test]
fn hysteresis_moves_a_new_chain_but_a_pin_and_exact_owner_keep_their_outlet() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let first = attempt(0);
    let sticky = Some(EgressStickyKey::SessionAffinity("heavy"));
    let initial = planner
        .select(&account, capacity(6), &hints(&first, sticky), &first, None)
        .unwrap();
    let heavy: Vec<_> = (1..3)
        .map(|index| fresh(&planner, &account, 6, index, Some("heavy")))
        .collect();
    assert!(
        heavy
            .iter()
            .all(|assignment| assignment.position() == initial.position())
    );
    let nearby = fresh(&planner, &account, 6, 3, Some("nearby"));
    let second_nearby = fresh(&planner, &account, 6, 4, Some("nearby"));
    assert_eq!(nearby.position(), 1);
    assert_eq!(second_nearby.position(), 1);
    let no_room = fresh(&planner, &account, 6, 5, Some("heavy"));
    assert_eq!(no_room.position(), 0);
    drop(second_nearby);
    let migrated = fresh(&planner, &account, 6, 6, Some("heavy"));
    assert_eq!(migrated.position(), 1);

    let retry = planner
        .select(&account, capacity(6), &hints(&first, sticky), &first, None)
        .unwrap();
    assert_eq!(retry.position(), 0);
    let continuation = attempt(7);
    let locator = owner(&account, 0, EgressContinuationState::Live);
    let continuation = planner
        .select(
            &account,
            capacity(6),
            &exact(&continuation, sticky),
            &continuation,
            Some(&locator),
        )
        .unwrap();
    assert_eq!(continuation.position(), 0);
    drop((
        heavy,
        initial,
        nearby,
        no_room,
        migrated,
        retry,
        continuation,
    ));
    assert_eq!(fresh(&planner, &account, 6, 8, Some("heavy")).position(), 1);
}

#[test]
fn websocket_sticky_with_history_stays_even_when_another_outlet_is_empty() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let locator = Locator {
        owner: None,
        downstream_has_state: true,
    };
    let sticky = Some(EgressStickyKey::DownstreamWebSocket("socket"));
    let first = attempt(0);
    assert_unavailable(
        &planner
            .select(
                &account,
                capacity(6),
                &hints(&first, sticky),
                &first,
                Some(&locator),
            )
            .unwrap_err(),
        "egress_pool_unavailable",
    );
    let initial = planner
        .select(&account, capacity(6), &hints(&first, sticky), &first, None)
        .unwrap();
    assert_eq!(initial.position(), 0);
    let assignments: Vec<_> = (1..4)
        .map(|index| {
            let attempt = attempt(index);
            planner
                .select(
                    &account,
                    capacity(6),
                    &hints(&attempt, sticky),
                    &attempt,
                    Some(&locator),
                )
                .unwrap()
        })
        .collect();
    assert!(
        assignments
            .iter()
            .all(|assignment| assignment.position() == 0)
    );

    planner.record_unreachable(&account, None, EgressUse::Fixed(account.outbound_proxy()));
    let next = attempt(4);
    let error = planner
        .select(
            &account,
            capacity(6),
            &hints(&next, sticky),
            &next,
            Some(&locator),
        )
        .unwrap_err();
    assert_unavailable(&error, "egress_pool_unavailable");
}

#[test]
fn cooling_an_outlet_raises_the_soft_cap_for_the_remaining_outlets() {
    let planner = EgressPlanner::new();
    let account = account(3);
    let primary = fresh(&planner, &account, 6, 0, Some("session"));
    let second = fresh(&planner, &account, 6, 1, Some("session"));
    assert_eq!((primary.position(), second.position()), (0, 0));
    let failed = attempt(2);
    let assignment = planner
        .select(&account, capacity(6), &hints(&failed, None), &failed, None)
        .unwrap();
    assert_eq!(assignment.position(), 1);
    planner.record_unreachable(
        &account,
        Some(failed.request_id()),
        EgressUse::Lease(&assignment),
    );
    assert_eq!(
        fresh(&planner, &account, 6, 3, Some("session")).position(),
        0
    );
}

#[test]
fn proxy_failure_moves_only_a_proven_unsent_request_and_keeps_its_failed_endpoint() {
    let account = account(3);
    for sent in [false, true] {
        let planner = EgressPlanner::new();
        let request = attempt(0);
        let hints = hints(&request, None);
        let original = planner
            .select(&account, capacity(6), &hints, &request, None)
            .unwrap();
        let retry = planner
            .select(&account, capacity(6), &hints, &request, None)
            .unwrap();
        assert_eq!((original.position(), retry.position()), (0, 0));
        if sent {
            original.mark_possibly_sent();
        }
        // 另一份分配仍有发送权时，当前 NotSent 失败不能解钉
        planner.record_unreachable(
            &account,
            Some(request.request_id()),
            EgressUse::Lease(&retry),
        );
        let result = planner.select(&account, capacity(6), &hints, &request, None);
        assert_unavailable(&result.unwrap_err(), "egress_pinned_unavailable");
        drop(original);
        let result = planner.select(&account, capacity(6), &hints, &request, None);
        if sent {
            assert_unavailable(&result.unwrap_err(), "egress_pinned_unavailable");
        } else {
            let replacement = result.unwrap();
            assert_ne!(replacement.position(), retry.position());
            let retried = planner
                .select(&account, capacity(6), &hints, &request, None)
                .unwrap();
            assert_eq!(replacement.position(), retried.position());
        }
    }
}

#[test]
fn a_send_marker_survives_unsent_proxy_feedback_within_the_same_attempt() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let request = attempt(0);
    let hints = hints(&request, None);
    let assignment = planner
        .select(&account, capacity(6), &hints, &request, None)
        .unwrap();
    assignment.mark_possibly_sent();
    planner.record_unreachable(
        &account,
        Some(request.request_id()),
        EgressUse::Lease(&assignment),
    );
    drop(assignment);
    let error = planner
        .select(&account, capacity(6), &hints, &request, None)
        .unwrap_err();
    assert_unavailable(&error, "egress_pinned_unavailable");
}

#[test]
fn routing_changes_keep_legacy_primary_pins_and_reject_removed_members() {
    let planner = EgressPlanner::new();
    let grouped = account(3);
    let legacy = grouped.clone().with_egress(EgressGroup::default());
    let off = account(1);
    let primary_attempt = attempt(0);
    let primary_hints = hints(&primary_attempt, None);
    let primary = planner
        .select(&legacy, capacity(6), &primary_hints, &primary_attempt, None)
        .unwrap();
    assert_eq!(primary.proxy(), legacy.outbound_proxy());
    assert_eq!(
        account_egress_key(&legacy, primary.proxy()),
        account_egress_key(&legacy, legacy.outbound_proxy())
    );
    let legacy_direct = legacy.with_outbound_proxy(None);
    assert!(
        fresh(&planner, &legacy_direct, 6, 1, None)
            .proxy()
            .is_none()
    );

    let member_attempt = attempt(2);
    let member_hints = hints(&member_attempt, None);
    let member = planner
        .select(&grouped, capacity(6), &member_hints, &member_attempt, None)
        .unwrap();
    assert_ne!(member.position(), 0);
    let pinned_primary = planner
        .select(
            &grouped,
            capacity(6),
            &primary_hints,
            &primary_attempt,
            None,
        )
        .unwrap();
    assert_eq!(pinned_primary.position(), 0);
    let error = planner
        .select(&off, capacity(6), &member_hints, &member_attempt, None)
        .unwrap_err();
    assert_unavailable(&error, "egress_pinned_unavailable");
    assert_eq!(fresh(&planner, &off, 6, 3, None).position(), 0);

    let blocked = grouped.with_outbound_proxy(None);
    let error = planner
        .select(
            &blocked,
            capacity(6),
            &hints(&attempt(4), None),
            &attempt(4),
            None,
        )
        .unwrap_err();
    assert_unavailable(&error, "egress_pool_unavailable");
}

#[test]
fn exact_continuation_requires_a_verified_owner_to_bypass_dial_cooldown() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let sticky_attempt = attempt(0);
    let sticky = Some(EgressStickyKey::SessionAffinity("session"));
    let primary = planner
        .select(
            &account,
            capacity(6),
            &hints(&sticky_attempt, sticky),
            &sticky_attempt,
            None,
        )
        .unwrap();
    assert_eq!(primary.position(), 0);
    planner.record_unreachable(&account, None, EgressUse::Fixed(account.outbound_proxy()));
    assert_eq!(
        fresh(&planner, &account, 6, 1, Some("session")).position(),
        1
    );
    let error = planner
        .select(
            &account,
            capacity(6),
            &hints(&sticky_attempt, sticky),
            &sticky_attempt,
            None,
        )
        .unwrap_err();
    assert_unavailable(&error, "egress_pinned_unavailable");

    for (index, state) in [EgressContinuationState::Live, EgressContinuationState::Lost]
        .into_iter()
        .enumerate()
    {
        let continuation = attempt(2 + index);
        let locator = owner(&account, 0, state);
        let selected = planner
            .select(
                &account,
                capacity(6),
                &exact(&continuation, sticky),
                &continuation,
                Some(&locator),
            )
            .unwrap();
        assert_eq!(selected.position(), 0);
    }
    let locator = Locator {
        owner: None,
        downstream_has_state: false,
    };
    let no_owner = attempt(4);
    assert_eq!(
        planner
            .select(
                &account,
                capacity(6),
                &exact(&no_owner, sticky),
                &no_owner,
                Some(&locator)
            )
            .unwrap()
            .position(),
        1
    );
}

#[test]
fn a_removed_or_conflicting_owner_returns_the_standard_continuation_recovery_error() {
    let planner = EgressPlanner::new();
    let grouped = account(2);
    let off = account(1);
    let request = attempt(0);
    let pinned = planner
        .select(
            &grouped,
            capacity(6),
            &hints(&request, None),
            &request,
            None,
        )
        .unwrap();
    assert_eq!(pinned.position(), 0);
    pinned.mark_possibly_sent();
    let locator = owner(&grouped, 1, EgressContinuationState::Live);
    for account in [&grouped, &off] {
        let error = planner
            .select(
                account,
                capacity(6),
                &exact(&request, None),
                &request,
                Some(&locator),
            )
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ProviderErrorKind::ContinuationRecoveryRequired
        );
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(
            error.continuation_recovery_disposition(),
            Some(ContinuationRecoveryDisposition::ClientReplayRequired)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cooldown_backoff_is_capped_and_only_current_epoch_success_resets_it() {
    let planner = EgressPlanner::new();
    let account = account(1);
    let stale = fresh(&planner, &account, 6, 0, None);
    for (index, seconds) in [30, 60, 120, 240, 480, 600, 600].into_iter().enumerate() {
        planner.record_unreachable(&account, None, EgressUse::Fixed(account.outbound_proxy()));
        planner.record_success(&account, &stale);
        advance(Duration::from_secs(seconds - 1)).await;
        let request = attempt(index + 1);
        let hints = hints(&request, None);
        let error = planner
            .select(&account, capacity(6), &hints, &request, None)
            .unwrap_err();
        assert_unavailable(&error, "egress_pool_unavailable");
        advance(Duration::from_secs(1)).await;
        let current = planner
            .select(&account, capacity(6), &hints, &request, None)
            .unwrap();
        if index == 6 {
            planner.record_success(&account, &current);
        }
    }
    planner.record_unreachable(&account, None, EgressUse::Fixed(account.outbound_proxy()));
    advance(Duration::from_secs(30)).await;
    assert_eq!(fresh(&planner, &account, 6, 8, None).position(), 0);
}

#[tokio::test(start_paused = true)]
async fn sticky_entries_expire_and_the_least_recently_used_entry_is_evicted() {
    let planner = EgressPlanner::new();
    let account = account(2);
    assert_eq!(fresh(&planner, &account, 0, 0, Some("old")).position(), 0);
    for index in 1..=4096 {
        drop(fresh(
            &planner,
            &account,
            0,
            index,
            Some(&index.to_string()),
        ));
    }
    let first = attempt(4097);
    let primary = owner(&account, 0, EgressContinuationState::Live);
    let hold_primary = planner
        .select(
            &account,
            capacity(0),
            &exact(&first, None),
            &first,
            Some(&primary),
        )
        .unwrap();
    let rebound = fresh(&planner, &account, 0, 4098, Some("old"));
    assert_eq!(rebound.position(), 1);
    drop(hold_primary);
    advance(Duration::from_secs(30 * 60)).await;
    assert_eq!(
        fresh(&planner, &account, 0, 4099, Some("old")).position(),
        0
    );
    assert_eq!(rebound.position(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_idle_account_with_a_finished_request_restarts_with_empty_counters() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let request_id = ModelRequestId::new("req_idle_egress").unwrap();
    let client_key_id = ClientApiKeyId::new("key_egress").unwrap();
    let trace = TraceContext::new(request_id.as_str());
    let metadata = Arc::new(ProviderLeaseMetadata {
        request_id: request_id.as_str().to_owned(),
        client_key_id: client_key_id.clone(),
        client_key_name: None,
        model: None,
        client_ip: None,
        started_at: SystemTime::now(),
    });
    let first = context(
        RequestAttemptContext::new(request_id, client_key_id)
            .with_trace(trace.clone())
            .with_lease_metadata(metadata),
        1,
        None,
        CancellationToken::new(),
    );
    let assigned = planner
        .select(&account, capacity(4), &hints(&first, None), &first, None)
        .unwrap();
    assert_eq!(assigned.position(), 0);
    let snapshot = trace.snapshot().unwrap();
    assert_eq!(
        snapshot["events"][0]["data"],
        serde_json::json!({
            "position": 0, "migrated": false, "inFlight": [
                {"position": 0, "shared": 1, "reserved": 0},
                {"position": 1, "shared": 0, "reserved": 0}
            ],
        })
    );
    drop((assigned, first));

    advance(Duration::from_millis(30 * 60 * 1000 - 500)).await;
    let other = account_with_id("acct_egress_unrelated", 2);
    drop(fresh(&planner, &other, 4, 1, None));
    // 全局轮询尚未再运行，回访账号时也应兑现空闲回收
    advance(Duration::from_millis(500)).await;
    assert_eq!(fresh(&planner, &account, 4, 2, None).position(), 0);
}

#[tokio::test]
async fn assignment_drop_on_cancellation_releases_its_inflight_slot() {
    let planner = Arc::new(EgressPlanner::new());
    let account = Arc::new(account(2));
    let (assigned, received) = tokio::sync::oneshot::channel();
    let task = tokio::spawn({
        let (planner, account) = (planner.clone(), account.clone());
        async move {
            let assignment = fresh(&planner, &account, 6, 0, None);
            assigned.send(assignment.position()).unwrap();
            std::future::pending::<()>().await;
            drop(assignment);
        }
    });
    assert_eq!(received.await.unwrap(), 0);
    let held = fresh(&planner, &account, 6, 1, None);
    assert_eq!(held.position(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(fresh(&planner, &account, 6, 2, None).position(), 0);
}

#[test]
fn member_retry_leaves_fixed_account_and_opening_budget_to_the_coordinator() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let required = Some(account.id().clone());
    let id = ModelRequestId::new("req_fixed_egress").unwrap();
    let request = RequestAttemptContext::new(id, ClientApiKeyId::new("key_egress").unwrap());
    let first = context(
        request.clone(),
        1,
        required.clone(),
        CancellationToken::new(),
    );
    let before = first.connection_budget().remaining_openings();
    let assignment = planner
        .select(&account, capacity(6), &hints(&first, None), &first, None)
        .unwrap();
    assert_eq!(first.connection_budget().remaining_openings(), before);
    assert_eq!(first.required_account(), required.as_ref());
    first.connection_budget().begin().unwrap();
    planner.record_unreachable(
        &account,
        Some(first.request_id()),
        EgressUse::Lease(&assignment),
    );

    let retry = context(request, 2, required.clone(), CancellationToken::new());
    // 最后一个成员从快照移除：固定账号只剩本请求已失败的主出口
    let off = account.clone().with_egress(EgressGroup {
        declared: true,
        members: Arc::from([]),
    });
    let error = planner
        .select(&off, capacity(6), &hints(&retry, None), &retry, None)
        .unwrap_err();
    assert_unavailable(&error, "egress_pool_unavailable");
    assert_eq!(retry.required_account(), required.as_ref());
    assert_eq!(retry.connection_budget().remaining_openings(), before - 1);

    // 既有策略决定重选同号时才有下一份分配，取得分配也不会新增 opening
    let alternative = planner
        .select(&account, capacity(6), &hints(&retry, None), &retry, None)
        .unwrap();
    assert_eq!(alternative.position(), 1);
    for _ in 1..before {
        retry.connection_budget().begin().unwrap();
    }
    assert!(retry.connection_budget().exhausted());
    assert!(retry.connection_budget().begin().is_err());
}

#[tokio::test(start_paused = true)]
async fn pin_capacity_is_global_and_full_table_never_evicts_a_live_pin() {
    let planner = EgressPlanner::new();
    let accounts = [account(2), account_with_id("acct_egress_other", 2)];
    let cancellation = CancellationToken::new();
    let oldest = attempt(0);
    let primary = planner
        .select(
            &accounts[0],
            capacity(6),
            &hints(&oldest, None),
            &oldest,
            None,
        )
        .unwrap();
    primary.mark_possibly_sent();
    for index in 1..1_000_000 {
        let request = RequestAttemptContext::new(
            ModelRequestId::new(format!("req_capacity_{index}")).unwrap(),
            ClientApiKeyId::new("key_egress").unwrap(),
        );
        let attempt = context(request, 1, None, cancellation.clone());
        drop(
            planner
                .select(
                    &accounts[index % 2],
                    capacity(6),
                    &hints(&attempt, None),
                    &attempt,
                    None,
                )
                .unwrap(),
        );
    }
    let overflow = attempt(1);
    let error = planner
        .select(
            &accounts[0],
            capacity(6),
            &hints(&overflow, None),
            &overflow,
            None,
        )
        .unwrap_err();
    assert_unavailable(&error, "egress_pin_capacity");
    let pinned = planner
        .select(
            &accounts[0],
            capacity(6),
            &hints(&oldest, None),
            &oldest,
            None,
        )
        .unwrap();
    assert_eq!(pinned.position(), primary.position());

    let legacy = accounts[0].clone().with_egress(EgressGroup::default());
    let legacy_outlet = planner
        .select(
            &legacy,
            capacity(6),
            &hints(&overflow, None),
            &overflow,
            None,
        )
        .unwrap();
    assert_eq!(legacy_outlet.position(), 0);
    cancellation.cancel();
    advance(Duration::from_secs(1)).await;
    assert!(
        planner
            .select(
                &accounts[1],
                capacity(6),
                &hints(&attempt(2), None),
                &attempt(2),
                None
            )
            .is_ok()
    );
    let error = planner
        .select(
            &accounts[0],
            capacity(6),
            &hints(&overflow, None),
            &overflow,
            None,
        )
        .unwrap_err();
    assert_unavailable(&error, "egress_pin_capacity");
}
