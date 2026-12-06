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
    profile::{CodexWireProfile, CodexWireProfileState},
    transport::{
        client::{CodexBackendClient, CodexClientError, account_egress_key},
        tls::CustomCaError,
    },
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

fn metadata(
    request_id: &ModelRequestId,
    client_key_id: &ClientApiKeyId,
) -> Arc<ProviderLeaseMetadata> {
    Arc::new(ProviderLeaseMetadata {
        request_id: request_id.as_str().to_owned(),
        client_key_id: client_key_id.clone(),
        client_key_name: None,
        model: None,
        client_ip: None,
        started_at: SystemTime::now(),
    })
}

pub(super) fn request(id: impl Into<String>) -> RequestAttemptContext {
    let id = ModelRequestId::new(id).unwrap();
    let key = ClientApiKeyId::new("key_egress").unwrap();
    let metadata = metadata(&id, &key);
    RequestAttemptContext::new(id, key).with_lease_metadata(metadata)
}

fn attempt(request_number: usize) -> AttemptContext {
    context(
        request(format!("req_egress_{request_number}")),
        1,
        None,
        CancellationToken::new(),
    )
}

fn traced_attempt(id: &str) -> (AttemptContext, TraceContext) {
    let trace = TraceContext::new(id);
    (
        context(
            request(id).with_trace(trace.clone()),
            1,
            None,
            CancellationToken::new(),
        ),
        trace,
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

pub(super) fn hints<'a>(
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

pub(super) fn capacity(limit: u32) -> (ProviderConcurrencyPool, AccountConcurrency) {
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
    if code == "egress_pinned_unavailable" {
        assert!(!error.retry_is_prohibited());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_launches_balance_new_sessions_and_bind_one_sticky_session() {
    for (outlets, count, limit, same_sticky) in [
        (5, 200, 200, false),
        (5, 78, 100, false),
        (5, 200, 1000, true),
        (10, 10, 10, false),
    ] {
        let planner = Arc::new(EgressPlanner::new());
        let account = Arc::new(account(outlets));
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
        let mut distribution = vec![0; usize::from(outlets)];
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
fn downstream_websocket_keeps_an_available_binding_and_rebinds_after_failure() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let locator = Locator {
        owner: None,
        downstream_has_state: true,
    };
    let sticky = Some(EgressStickyKey::DownstreamWebSocket("socket"));
    let (first, trace) = traced_attempt("req_missing_ws_binding");
    let initial = planner
        .select(
            &account,
            capacity(6),
            &hints(&first, sticky),
            &first,
            Some(&locator),
        )
        .unwrap();
    assert_eq!(initial.position(), 0);
    assert_eq!(
        trace.snapshot().unwrap()["events"][0]["stage"],
        "egress.sticky_rebound"
    );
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
    let (next, trace) = traced_attempt("req_cooling_ws_binding");
    let rebound = planner
        .select(
            &account,
            capacity(6),
            &hints(&next, sticky),
            &next,
            Some(&locator),
        )
        .unwrap();
    assert_eq!(rebound.position(), 1);
    assert_eq!(
        trace.snapshot().unwrap()["events"][0]["stage"],
        "egress.sticky_rebound"
    );
}

#[test]
fn a_downstream_websocket_without_continuation_state_moves_without_a_rebound() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let stateless = Locator {
        owner: None,
        downstream_has_state: false,
    };
    let sticky = Some(EgressStickyKey::DownstreamWebSocket("socket"));
    let first = attempt(0);
    let initial = planner
        .select(
            &account,
            capacity(6),
            &hints(&first, sticky),
            &first,
            Some(&stateless),
        )
        .unwrap();
    assert_eq!(initial.position(), 0);
    drop(initial);

    planner.record_unreachable(&account, None, EgressUse::Fixed(account.outbound_proxy()));
    let (next, trace) = traced_attempt("req_stateless_ws_binding");
    let moved = planner
        .select(
            &account,
            capacity(6),
            &hints(&next, sticky),
            &next,
            Some(&stateless),
        )
        .unwrap();
    assert_eq!(moved.position(), 1);
    let event = &trace.snapshot().unwrap()["events"][0];
    assert_eq!(event["stage"], "egress.selected");
    assert_eq!(event["data"]["migrated"], true);
}

#[tokio::test(start_paused = true)]
async fn downstream_websocket_survives_the_first_member_and_keeps_its_idle_binding() {
    let planner = EgressPlanner::new();
    let grouped = account(2);
    let legacy = grouped.clone().with_egress(EgressGroup::default());
    let sticky = Some(EgressStickyKey::DownstreamWebSocket("socket"));
    let first = attempt(0);
    let assigned = planner
        .select(&legacy, capacity(2), &hints(&first, sticky), &first, None)
        .unwrap();
    assert_eq!(assigned.position(), 0);
    drop((assigned, first));
    advance(Duration::from_mins(55)).await;

    let locator = Locator {
        owner: None,
        downstream_has_state: true,
    };
    let held = fresh(&planner, &grouped, 2, 1, None);
    assert_eq!(held.position(), 0);
    let (next, trace) = traced_attempt("req_ws_after_first_member");
    let assigned = planner
        .select(
            &grouped,
            capacity(2),
            &hints(&next, sticky),
            &next,
            Some(&locator),
        )
        .unwrap();
    assert_eq!(assigned.position(), 0);
    assert_eq!(
        trace.snapshot().unwrap()["events"][0]["stage"],
        "egress.selected"
    );
    drop((assigned, next, held));

    advance(Duration::from_mins(60)).await;
    let held = fresh(&planner, &grouped, 2, 2, None);
    let (next, trace) = traced_attempt("req_ws_binding_expired");
    let rebound = planner
        .select(
            &grouped,
            capacity(2),
            &hints(&next, sticky),
            &next,
            Some(&locator),
        )
        .unwrap();
    assert_ne!(rebound.position(), held.position());
    assert_eq!(
        trace.snapshot().unwrap()["events"][0]["stage"],
        "egress.sticky_rebound"
    );
}

#[test]
fn exact_owner_handoff_updates_downstream_sticky_and_an_older_pin_preserves_it() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let sticky = Some(EgressStickyKey::DownstreamWebSocket("socket"));
    let first = attempt(0);
    let initial = planner
        .select(&account, capacity(2), &hints(&first, sticky), &first, None)
        .unwrap();
    assert_eq!(initial.position(), 0);

    let handoff = attempt(1);
    let owner = Locator {
        downstream_has_state: true,
        ..owner(&account, 1, EgressContinuationState::Live)
    };
    let continued = planner
        .select(
            &account,
            capacity(2),
            &exact(&handoff, sticky),
            &handoff,
            Some(&owner),
        )
        .unwrap();
    assert_eq!(continued.position(), 1);
    let retry = planner
        .select(
            &account,
            capacity(2),
            &hints(&first, sticky),
            &first,
            Some(&owner),
        )
        .unwrap();
    assert_eq!(retry.position(), 0);

    let next = attempt(2);
    let selected = planner
        .select(
            &account,
            capacity(2),
            &hints(&next, sticky),
            &next,
            Some(&owner),
        )
        .unwrap();
    assert_eq!(selected.position(), 1);
}

#[test]
fn a_lost_owner_keeps_the_downstream_binding_on_its_current_outlet() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let sticky = Some(EgressStickyKey::DownstreamWebSocket("socket"));
    let first = attempt(0);
    let initial = planner
        .select(&account, capacity(2), &hints(&first, sticky), &first, None)
        .unwrap();
    assert_eq!(initial.position(), 0);

    // 旧响应只剩墓碑时仍按归属出口失败，但不能把会话的后续新链拉回该出口
    let replay = attempt(1);
    let lost = Locator {
        downstream_has_state: true,
        ..owner(&account, 1, EgressContinuationState::Lost)
    };
    let continued = planner
        .select(
            &account,
            capacity(2),
            &exact(&replay, sticky),
            &replay,
            Some(&lost),
        )
        .unwrap();
    assert_eq!(continued.position(), 1);
    drop(continued);

    let next = attempt(2);
    let selected = planner
        .select(
            &account,
            capacity(2),
            &hints(&next, sticky),
            &next,
            Some(&lost),
        )
        .unwrap();
    assert_eq!(selected.position(), 0);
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
fn completed_sent_attempt_prevents_a_later_unsent_failure_from_moving_the_pin() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let request = request("req_sequential_egress");
    let first = context(request.clone(), 1, None, CancellationToken::new());
    let sent = planner
        .select(&account, capacity(6), &hints(&first, None), &first, None)
        .unwrap();
    assert_eq!(sent.position(), 0);
    sent.mark_possibly_sent();
    drop((sent, first));

    let second = context(request.clone(), 2, None, CancellationToken::new());
    let failed = planner
        .select(&account, capacity(6), &hints(&second, None), &second, None)
        .unwrap();
    assert_eq!(failed.position(), 0);
    assert!(!failed.possibly_sent());
    planner.record_unreachable(
        &account,
        Some(second.request_id()),
        EgressUse::Lease(&failed),
    );
    drop((failed, second));

    let third = context(request, 3, None, CancellationToken::new());
    let error = planner
        .select(&account, capacity(6), &hints(&third, None), &third, None)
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
async fn concurrent_failures_back_off_once_and_reused_owner_success_does_not_reset() {
    let planner = EgressPlanner::new();
    let account = account(1);
    let concurrent: Vec<_> = (0..3)
        .map(|index| {
            let attempt = attempt(index);
            let lease = planner
                .select(
                    &account,
                    capacity(6),
                    &hints(&attempt, None),
                    &attempt,
                    None,
                )
                .unwrap();
            (attempt, lease)
        })
        .collect();
    for (attempt, lease) in &concurrent[..2] {
        planner.record_unreachable(
            &account,
            Some(attempt.request_id()),
            EgressUse::Lease(lease),
        );
    }

    let next = attempt(3);
    let owner = owner(&account, 0, EgressContinuationState::Live);
    let reused = planner
        .select(
            &account,
            capacity(6),
            &exact(&next, None),
            &next,
            Some(&owner),
        )
        .unwrap();
    planner.record_success(&account, &reused);
    let probe = attempt(4);
    advance(Duration::from_secs(29)).await;
    let error = planner
        .select(&account, capacity(6), &hints(&probe, None), &probe, None)
        .unwrap_err();
    assert_unavailable(&error, "egress_pool_unavailable");
    advance(Duration::from_secs(1)).await;

    let (late_attempt, late_lease) = &concurrent[2];
    planner.record_unreachable(
        &account,
        Some(late_attempt.request_id()),
        EgressUse::Lease(late_lease),
    );
    let current = planner
        .select(&account, capacity(6), &hints(&probe, None), &probe, None)
        .unwrap();
    planner.record_unreachable(
        &account,
        Some(probe.request_id()),
        EgressUse::Lease(&current),
    );
    let next = attempt(5);
    advance(Duration::from_secs(59)).await;
    let error = planner
        .select(&account, capacity(6), &hints(&next, None), &next, None)
        .unwrap_err();
    assert_unavailable(&error, "egress_pool_unavailable");
    advance(Duration::from_secs(1)).await;
    assert_eq!(
        planner
            .select(&account, capacity(6), &hints(&next, None), &next, None)
            .unwrap()
            .position(),
        0
    );
}

#[test]
fn a_late_failure_from_an_older_dial_batch_still_moves_its_unsent_request() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let sticky = Some(EgressStickyKey::SessionAffinity("dial-batch"));
    let late = attempt(0);
    let stale = planner
        .select(&account, capacity(6), &hints(&late, sticky), &late, None)
        .unwrap();
    let first = attempt(1);
    let current = planner
        .select(&account, capacity(6), &hints(&first, sticky), &first, None)
        .unwrap();
    assert_eq!((stale.position(), current.position()), (0, 0));

    planner.record_unreachable(
        &account,
        Some(first.request_id()),
        EgressUse::Lease(&current),
    );
    // 同批拨号已由首个反馈推进冷却，迟到失败只记录本请求的失败出口
    planner.record_unreachable(&account, Some(late.request_id()), EgressUse::Lease(&stale));
    let moved = planner
        .select(&account, capacity(6), &hints(&late, None), &late, None)
        .unwrap();
    assert_eq!(moved.position(), 1);
}

#[test]
fn client_checks_the_assignment_account_and_shares_its_send_marker() {
    let planner = EgressPlanner::new();
    let account = account(2);
    let other = account_with_id("acct_egress_wrong_account", 1);
    let backend = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        "http://127.0.0.1:9/",
        CodexWireProfileState::new(CodexWireProfile::default()),
    );
    let main = fresh(&planner, &account, 2, 0, None);
    assert_eq!(main.position(), 0);
    let member = fresh(&planner, &account, 2, 1, None);
    assert_eq!(member.position(), 1);
    let standalone_member = EgressAssignment::member(&account.egress().members[0]);
    let standalone_primary = EgressAssignment::primary(&account);
    for assignment in [&main, &member, &standalone_member, &standalone_primary] {
        assert!(matches!(
            backend.for_account_egress(&other, assignment),
            Err(CodexClientError::CustomCa(
                CustomCaError::ProxyConfiguration
            ))
        ));
        let client = backend.for_account_egress(&account, assignment).unwrap();
        let clone = client.clone();
        let marker = client.egress_send_marker().unwrap();
        let clone_marker = clone.egress_send_marker().unwrap();
        assert!(assignment.owns_send_marker(marker) && assignment.owns_send_marker(clone_marker));
        assert!(!assignment.possibly_sent());
        clone_marker.mark();
        assert!(assignment.possibly_sent());
    }
    // 别处分配构建的 client 不属于本份分配，借用前须据此重建
    let foreign = backend.for_account_egress(&account, &member).unwrap();
    assert!(!main.owns_send_marker(foreign.egress_send_marker().unwrap()));
}

#[test]
fn grouped_requests_need_lease_metadata_to_record_a_pin() {
    let planner = EgressPlanner::new();
    let grouped = account(2);
    let legacy = grouped.clone().with_egress(EgressGroup::default());
    let attempt = context(
        RequestAttemptContext::new(
            ModelRequestId::new("req_missing_lease_metadata").unwrap(),
            ClientApiKeyId::new("key_egress").unwrap(),
        ),
        1,
        None,
        CancellationToken::new(),
    );
    let hints = hints(&attempt, None);
    let error = planner
        .select(&grouped, capacity(6), &hints, &attempt, None)
        .unwrap_err();
    assert_unavailable(&error, "egress_pin_metadata_missing");
    assert_eq!(
        planner
            .select(&legacy, capacity(6), &hints, &attempt, None)
            .unwrap()
            .position(),
        0
    );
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
async fn an_expired_session_binding_is_not_reported_as_a_migration() {
    let planner = EgressPlanner::new();
    let account = account_with_id("acct_egress_expired_migration", 2);
    let held = fresh(&planner, &account, 6, 0, Some("expiring"));
    assert_eq!(held.position(), 0);
    advance(Duration::from_secs(30 * 60)).await;

    let (next, trace) = traced_attempt("req_expired_session_binding");
    let selected = planner
        .select(
            &account,
            capacity(6),
            &hints(&next, Some(EgressStickyKey::SessionAffinity("expiring"))),
            &next,
            None,
        )
        .unwrap();
    assert_eq!(selected.position(), 1);
    assert_eq!(
        trace.snapshot().unwrap()["events"][0]["data"]["migrated"],
        false
    );
}

#[tokio::test(start_paused = true)]
async fn an_active_account_drops_expired_sticky_entries_on_selection_and_sweep() {
    let planner = EgressPlanner::new();
    let account = account_with_id("acct_egress_sticky_expiry", 2);
    let sticky_entries = |planner: &EgressPlanner| {
        planner
            .retained_state(account.id())
            .map(|(_, sticky)| sticky)
    };
    // 在途请求让账号保持活跃，只能靠过期清理回收旧绑定
    let held = fresh(&planner, &account, 0, 0, None);
    for index in 1..=100 {
        drop(fresh(
            &planner,
            &account,
            0,
            index,
            Some(&format!("expired-{index}")),
        ));
    }
    assert_eq!(sticky_entries(&planner), Some(100));
    advance(Duration::from_secs(30 * 60)).await;
    drop(fresh(&planner, &account, 0, 101, Some("live")));
    assert_eq!(sticky_entries(&planner), Some(1));

    for index in 102..=150 {
        drop(fresh(
            &planner,
            &account,
            0,
            index,
            Some(&format!("later-{index}")),
        ));
    }
    assert_eq!(sticky_entries(&planner), Some(50));
    advance(Duration::from_secs(30 * 60)).await;
    // 不再访问该账号，由全局清扫逐个分片回收过期条目
    let driver = account_with_id("acct_egress_sticky_sweep_driver", 2);
    for index in 151..=250 {
        advance(Duration::from_secs(1)).await;
        drop(fresh(&planner, &driver, 0, index, None));
        if sticky_entries(&planner) == Some(0) {
            break;
        }
    }
    assert_eq!(sticky_entries(&planner), Some(0));
    drop(held);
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

#[tokio::test(start_paused = true)]
async fn a_backlog_larger_than_one_sweep_is_reclaimed_in_consecutive_short_rounds() {
    let planner = EgressPlanner::new();
    let account = account_with_id("acct_egress_pin_backlog", 2);
    let pins = |planner: &EgressPlanner| planner.retained_state(account.id()).map(|(pins, _)| pins);
    for index in 0..5000 {
        drop(fresh(&planner, &account, 0, index, None));
    }
    assert_eq!(pins(&planner), Some(5000));
    advance(Duration::from_secs(30 * 60)).await;

    let driver = account_with_id("acct_egress_pin_backlog_driver", 2);
    let mut request = 5000;
    let mut sweep = |planner: &EgressPlanner| {
        request += 1;
        drop(fresh(planner, &driver, 0, request, None));
    };
    // 单轮最多回收 2048 个钉住，未扫完的账号须在下一轮短间隔内续扫
    for _ in 0..100 {
        advance(Duration::from_secs(1)).await;
        sweep(&planner);
        if pins(&planner) != Some(5000) {
            break;
        }
    }
    assert!(pins(&planner).is_some_and(|pins| pins < 5000));
    for _ in 0..2 {
        advance(Duration::from_millis(10)).await;
        sweep(&planner);
    }
    assert_eq!(pins(&planner), None);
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
    let request = request("req_fixed_egress");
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
async fn pin_capacity_is_global_and_remembers_legacy_sends_across_an_overflow() {
    let planner = EgressPlanner::new();
    let accounts = [account(2), account_with_id("acct_egress_other", 2)];
    let cancellation = CancellationToken::new();
    let key = ClientApiKeyId::new("key_egress").unwrap();
    let batch_owner = metadata(&ModelRequestId::new("req_capacity_batch").unwrap(), &key);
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
            key.clone(),
        )
        .with_lease_metadata(batch_owner.clone());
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
    let overflow_request = request("req_capacity_overflow");
    let overflow = context(overflow_request.clone(), 1, None, CancellationToken::new());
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
    legacy_outlet.mark_possibly_sent();
    drop((legacy_outlet, overflow));
    drop(batch_owner);

    // 每次只清扫有限条目，轮到有已结清请求的分片后重新获得容量
    let newcomer = attempt(2);
    let mut recovered = false;
    for _ in 0..64 {
        advance(Duration::from_secs(1)).await;
        let result = planner.select(
            &accounts[1],
            capacity(6),
            &hints(&newcomer, None),
            &newcomer,
            None,
        );
        match result {
            Ok(_) => {
                recovered = true;
                break;
            }
            Err(error) => assert_unavailable(&error, "egress_pin_capacity"),
        }
    }
    assert!(recovered);
    let second = context(overflow_request.clone(), 2, None, CancellationToken::new());
    let failed = planner
        .select(&legacy, capacity(6), &hints(&second, None), &second, None)
        .unwrap();
    assert_eq!(failed.position(), 0);
    assert!(!failed.possibly_sent());
    planner.record_unreachable(
        &legacy,
        Some(second.request_id()),
        EgressUse::Lease(&failed),
    );
    drop((failed, second));

    let third = context(overflow_request, 3, None, CancellationToken::new());
    let error = planner
        .select(
            &accounts[0],
            capacity(6),
            &hints(&third, None),
            &third,
            None,
        )
        .unwrap_err();
    assert_unavailable(&error, "egress_pinned_unavailable");
}
