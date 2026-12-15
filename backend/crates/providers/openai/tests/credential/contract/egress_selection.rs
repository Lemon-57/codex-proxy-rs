//! 验证候选筛选使用请求钉住和出口冷却，并保留诊断与会话归属的语义

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime},
};

use gateway_core::{
    account::{
        AccountFeedbackStats, EgressGroup, EgressMember, OutboundProxy, ProviderAccount,
        ProviderAccountStore as _, QuotaAccessChange, QuotaEvidence, QuotaState,
    },
    concurrency::ConcurrencyQueuePolicy,
    engine::{
        AccountAttemptContext, AttemptContext, RequestAttemptContext,
        continuation::{ContinuationBinding, NativeContinuationPin, PreviousResponseId},
        probe::AccountProbeTarget,
        provider::{Provider, ProviderRequest},
    },
    error::ProviderErrorKind,
    lifecycle::CancellationToken,
    operation::{GenerateRequest, Operation, ProtocolPayload},
    routing::{
        ClientRoutingScope, ConfigRevision, FrozenAccountScope, ModelCapabilities, ProviderModel,
        PublicModelId, RoutingContext, RuntimeAccount, RuntimeAccountDirectory, RuntimeSnapshot,
        UpstreamModelId,
    },
    upstream::UpstreamSendState,
};
use provider_openai::{
    CodexProvider, OFFICIAL_CODEX_BASE_URL,
    credential::{
        CodexCredentialAdmin, CodexCredentialCatalogService, CodexCredentialLease,
        CodexCredentialQuotaService, CodexCredentialSelector, CredentialSelectionError,
        ImportCodexOAuthCredential, SelectCodexCredential,
        egress::{
            EgressAssignment, EgressContinuationLocator, EgressContinuationState, EgressHints,
            EgressPlanner, EgressUse,
        },
    },
    profile::{CodexWireProfile, CodexWireProfileState},
    transport::{CodexWebSocketPool, client::account_egress_key},
};
use serde_json::json;
use url::Url;

use super::super::egress::{capacity, hints, request};
use crate::support::{
    MemoryAccountStore, MemoryCooldownPort, MemorySessionAffinity, TestLeaseCoordinator,
    account_policy, catalog_cache, profile, runtime_policy, secret,
};

fn proxy(port: u16) -> OutboundProxy {
    OutboundProxy::parse(&format!("http://127.0.0.1:{port}/")).unwrap()
}

fn member() -> EgressMember {
    EgressMember::new(1, proxy(30031))
}

async fn seed(
    store: &MemoryAccountStore,
    id: &str,
    primary: bool,
    egress: EgressGroup,
) -> ProviderAccount {
    let mut input = CodexCredentialAdmin
        .prepare_import(ImportCodexOAuthCredential {
            account_id: id.to_owned(),
            name: id.to_owned(),
            secret: secret("egress-fixture"),
            verified_account: profile(id),
            next_refresh_at: None,
            enabled: true,
        })
        .unwrap();
    input.account = input
        .account
        .with_outbound_proxy(primary.then(|| proxy(25031)))
        .with_egress(egress);
    let account = input.account.clone();
    store.create_account(input).await.unwrap();
    account
}

fn group() -> EgressGroup {
    EgressGroup {
        declared: true,
        members: Arc::from([member()]),
    }
}

fn scope(accounts: &[&ProviderAccount]) -> Arc<FrozenAccountScope> {
    let accounts = accounts
        .iter()
        .map(|account| {
            (
                account.id().clone(),
                RuntimeAccount::new(account.provider().clone(), BTreeSet::new()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(accounts)),
        ClientRoutingScope::all_accounts(),
    ))
}

fn attempt(
    request: RequestAttemptContext,
    accounts: AccountAttemptContext,
    continuation: Option<ContinuationBinding>,
) -> AttemptContext {
    AttemptContext::new(
        request,
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(60),
        account_policy(),
        accounts,
        continuation,
        CancellationToken::new(),
    )
}

fn ordinary(request: RequestAttemptContext, accounts: &[&ProviderAccount]) -> AttemptContext {
    attempt(
        request,
        AccountAttemptContext::default().with_account_scope(scope(accounts)),
        None,
    )
}

async fn select(
    selector: &CodexCredentialSelector,
    attempt: &AttemptContext,
) -> Result<CodexCredentialLease, CredentialSelectionError> {
    selector
        .select(&SelectCodexCredential {
            protocol: gateway_protocol::openai::OPENAI_PROTOCOL,
            upstream_model: "gpt-5.4",
            request_url: &Url::parse(OFFICIAL_CODEX_BASE_URL).unwrap(),
            attempt,
            session_affinity_key: None,
        })
        .await
}

fn plan(account: &ProviderAccount, attempt: &AttemptContext) -> EgressAssignment {
    EgressPlanner::shared()
        .select(account, capacity(2), &hints(attempt, None), attempt, None)
        .unwrap()
}

fn fail(account: &ProviderAccount, attempt: &AttemptContext, assignment: &EgressAssignment) {
    EgressPlanner::shared().record_unreachable(
        account,
        Some(attempt.request_id()),
        EgressUse::Lease(assignment),
    );
}

#[tokio::test]
async fn blocked_group_is_excluded_even_for_a_diagnostic() {
    let store = Arc::new(MemoryAccountStore::default());
    let blocked = seed(&store, "acct_egress_selection_blocked", false, group()).await;
    let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let normal = ordinary(request("req_egress_select_blocked"), &[&blocked]);
    let diagnostic = attempt(
        request("req_egress_probe_blocked"),
        AccountAttemptContext::diagnostic(
            BTreeSet::new(),
            AccountProbeTarget::ConnectionTest(blocked.id().clone()),
            None,
        ),
        None,
    );
    for attempt in [normal, diagnostic] {
        assert!(matches!(
            select(&selector, &attempt).await,
            Err(CredentialSelectionError::NoEligibleCredential)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn cooling_filters_only_unavailable_accounts_and_reports_the_earliest_expiry() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed(&store, "acct_egress_selection_cooling", true, group()).await;
    let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let primary_attempt = ordinary(request("req_cooling_primary"), &[&account]);
    let primary = plan(&account, &primary_attempt);
    assert_eq!(primary.position(), 0);
    fail(&account, &primary_attempt, &primary);
    tokio::time::advance(Duration::from_secs(8)).await;

    let member_attempt = ordinary(request("req_cooling_member"), &[&account]);
    let lease = select(&selector, &member_attempt).await.unwrap();
    assert_eq!(lease.account_id(), account.id());
    let member = plan(lease.account(), &member_attempt);
    assert_eq!(member.position(), 1);
    fail(lease.account(), &member_attempt, &member);
    drop((lease, member, primary));

    let next = ordinary(request("req_select_all_cooling"), &[&account]);
    let error = select(&selector, &next).await.unwrap_err();
    assert!(
        matches!(error, CredentialSelectionError::CapacityUnavailable { retry_after: Some(delay) } if delay == Duration::from_secs(22))
    );
    tokio::time::advance(Duration::from_secs(22)).await;
    assert_eq!(
        select(&selector, &next).await.unwrap().account_id(),
        account.id()
    );
}

#[tokio::test(start_paused = true)]
async fn reading_an_older_candidate_preserves_cooldown_for_a_new_member() {
    let store = Arc::new(MemoryAccountStore::default());
    let old = seed(
        &store,
        "acct_egress_selection_stale",
        true,
        EgressGroup {
            declared: true,
            members: Arc::from([]),
        },
    )
    .await;
    let current = old.clone().with_egress(group());
    let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let first = ordinary(request("req_egress_projected_primary"), &[&current]);
    let second = ordinary(request("req_egress_projected_member"), &[&current]);
    let primary = plan(&current, &first);
    let member = plan(&current, &second);
    assert_eq!(member.position(), 1);
    fail(&current, &second, &member);
    drop((primary, member));

    let next = ordinary(request("req_egress_old_projection"), &[&old]);
    assert_eq!(
        select(&selector, &next).await.unwrap().account_id(),
        old.id()
    );
    EgressPlanner::shared().record_unreachable(
        &current,
        None,
        EgressUse::Fixed(current.outbound_proxy()),
    );
    let excluded = EgressPlanner::shared()
        .select(&current, capacity(2), &hints(&next, None), &next, None)
        .unwrap_err();
    assert_eq!(
        excluded.diagnostic().unwrap().code(),
        Some("egress_pool_unavailable")
    );
}

#[tokio::test(start_paused = true)]
async fn a_pin_excludes_the_account_when_it_cannot_move_from_a_failed_or_cooling_exit() {
    for (id, lease_failure) in [
        ("acct_egress_pinned_failed", true),
        ("acct_egress_pinned_cooling", false),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        let account = seed(&store, id, true, group()).await;
        let other = seed(
            &store,
            "acct_egress_pinned_alternative",
            false,
            EgressGroup::default(),
        )
        .await;
        let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
        let request = request(format!("req_pinned_{lease_failure}"));
        let first = ordinary(request.clone(), &[&account]);
        let pinned = plan(&account, &first);
        assert_eq!(pinned.position(), 0);
        pinned.mark_possibly_sent();
        if lease_failure {
            fail(&account, &first, &pinned);
        } else {
            EgressPlanner::shared().record_unreachable(
                &account,
                None,
                EgressUse::Fixed(pinned.proxy()),
            );
        }
        drop((pinned, first));

        let fixed = ordinary(request.clone(), &[&account]);
        let error = select(&selector, &fixed).await.unwrap_err();
        if lease_failure {
            assert!(matches!(
                error,
                CredentialSelectionError::NoEligibleCredential
            ));
        } else {
            assert!(matches!(
                error,
                CredentialSelectionError::CapacityUnavailable {
                    retry_after: Some(_)
                }
            ));
        }
        let retry = ordinary(request, &[&account, &other]);
        assert_eq!(
            select(&selector, &retry).await.unwrap().account_id(),
            other.id()
        );
    }
}

struct Owner(String);

impl EgressContinuationLocator for Owner {
    fn continuation_owner(
        &self,
        _account: &str,
        response_id: &str,
    ) -> Option<(String, EgressContinuationState)> {
        assert_eq!(response_id, "resp_owner");
        Some((self.0.clone(), EgressContinuationState::Live))
    }

    fn downstream_has_continuation_state(&self, _account: &str, _downstream: &str) -> bool {
        false
    }
}

#[tokio::test(start_paused = true)]
async fn native_owner_and_both_diagnostic_probes_can_use_cooling_exits() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed(&store, "acct_egress_selection_native", true, group()).await;
    let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
    for id in ["req_native_cool_primary", "req_native_cool_member"] {
        let attempt = ordinary(request(id), &[&account]);
        let assigned = plan(&account, &attempt);
        fail(&account, &attempt, &assigned);
    }

    let native_request = request("req_select_native_egress");
    let pin = NativeContinuationPin::new(
        PreviousResponseId::new("resp_client"),
        PreviousResponseId::new("resp_owner"),
        gateway_core::policy::ClientApiKeyId::new("key_egress").unwrap(),
        account.provider().clone(),
        account.id().clone(),
    );
    let native = attempt(
        native_request,
        AccountAttemptContext::default().with_account_scope(scope(&[&account])),
        Some(ContinuationBinding::Pinned(pin)),
    );
    let lease = select(&selector, &native).await.unwrap();
    let owner = Owner(account_egress_key(
        &account,
        Some(account.egress().members[0].proxy()),
    ));
    let hints = EgressHints {
        response_id: Some("resp_owner"),
        exact_websocket_continuation: true,
        ..hints(&native, None)
    };
    let continued = EgressPlanner::shared()
        .select(
            lease.account(),
            lease.egress_capacity(),
            &hints,
            &native,
            Some(&owner),
        )
        .unwrap();
    assert_eq!(continued.position(), 1);
    drop((continued, lease));

    for (id, target) in [
        (
            "req_egress_connection_test",
            AccountProbeTarget::ConnectionTest(account.id().clone()),
        ),
        (
            "req_egress_freeze_recovery",
            AccountProbeTarget::FreezeRecovery(account.id().clone()),
        ),
    ] {
        let probe = attempt(
            request(id),
            AccountAttemptContext::diagnostic(BTreeSet::new(), target, None),
            None,
        );
        let lease = select(&selector, &probe).await.unwrap();
        assert_eq!(lease.account_id(), account.id());
        drop(plan(lease.account(), &probe));
    }
}

#[tokio::test(start_paused = true)]
async fn ungrouped_accounts_keep_legacy_selection_with_planner_state() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed(
        &store,
        "acct_egress_ungrouped_selection",
        true,
        EgressGroup::default(),
    )
    .await;
    let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let attempt = ordinary(request("req_egress_ungrouped"), &[&account]);
    let assigned = plan(&account, &attempt);
    assigned.mark_possibly_sent();
    fail(&account, &attempt, &assigned);
    drop(assigned);

    let lease = select(&selector, &attempt).await.unwrap();
    assert_eq!(lease.account_id(), account.id());
    assert_eq!(
        plan(lease.account(), &attempt).proxy(),
        account.outbound_proxy()
    );
}

/// 经完整 Provider 入口执行，会话子线程只跟随父线程已绑定的账号
fn session_provider(
    store: &Arc<MemoryAccountStore>,
    leases: Arc<TestLeaseCoordinator>,
    affinity: Arc<MemorySessionAffinity>,
) -> Arc<CodexProvider> {
    let selector = super::selector_with_affinity(store, leases, affinity);
    let base_url = "http://127.0.0.1:9".to_owned();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let profile = CodexWireProfileState::new(CodexWireProfile::default());
    let catalog = Arc::new(CodexCredentialCatalogService::new(
        store.repository(),
        profile.clone(),
        http.clone(),
        base_url.clone(),
        catalog_cache(),
        runtime_policy(),
    ));
    let quota = Arc::new(CodexCredentialQuotaService::new(
        store.repository(),
        profile.clone(),
        http.clone(),
        base_url.clone(),
        Arc::new(MemoryCooldownPort::new()),
        runtime_policy(),
        Default::default(),
    ));
    Arc::new(
        CodexProvider::new(
            Arc::new(selector),
            catalog,
            quota,
            Arc::new(AccountFeedbackStats::default()),
            http,
            profile,
            base_url,
            Arc::new(CodexWebSocketPool::new(Duration::from_mins(55))),
            0,
        )
        .unwrap(),
    )
}

fn session_request(thread: &str, accounts: &[&ProviderAccount]) -> ProviderRequest {
    let body = json!({"model":"gpt-5.4", "input":"fixture", "client_metadata": {"session_id":"parent", "thread_id":thread}});
    let payload =
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap();
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(payload));
    let provider = accounts[0].provider().clone();
    let model = ProviderModel::new(
        provider.clone(),
        UpstreamModelId::new("gpt-5.4").unwrap(),
        ModelCapabilities::new(BTreeSet::from([operation.kind()]), Some(32_000))
            .with_upstream_feature_validation(),
    );
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![provider],
        vec![model],
        vec![],
    )
    .unwrap();
    let plan = snapshot
        .plan(
            &PublicModelId::new("gpt-5.4").unwrap(),
            &operation,
            scope(accounts),
            &RoutingContext::default(),
        )
        .unwrap();
    ProviderRequest::new(operation, plan.candidates()[0].clone())
}

/// 子线程允许排队等待父线程账号，用于观察等待期间的重查范围
fn queued(request: RequestAttemptContext, accounts: &[&ProviderAccount]) -> AttemptContext {
    AttemptContext::new(
        request,
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(60),
        account_policy().with_queue(ConcurrencyQueuePolicy {
            max_waiting: 10,
            timeout: Duration::from_secs(3),
        }),
        AccountAttemptContext::default().with_account_scope(scope(accounts)),
        None,
        CancellationToken::new(),
    )
}

/// 父线程在单账号范围内建立绑定，子线程随后可在更大的范围内跟随该账号
async fn bind_parent(provider: &Arc<CodexProvider>, account: &ProviderAccount, id: &str) {
    let root = ordinary(request(id), &[account]);
    let stream = provider
        .clone()
        .execute(session_request("parent", &[account]), root)
        .await
        .unwrap();
    drop(stream);
}

fn cool_both_outlets(account: &ProviderAccount, prefix: &str) {
    for outlet in ["primary", "member"] {
        let failure = ordinary(request(format!("{prefix}_{outlet}")), &[account]);
        let assignment = plan(account, &failure);
        fail(account, &failure, &assignment);
    }
}

#[tokio::test(start_paused = true)]
async fn follow_only_returns_without_queuing_when_the_bound_pool_is_cooling() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed(&store, "acct_egress_follow_only", true, group()).await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = session_provider(&store, leases.clone(), affinity.clone());
    bind_parent(&provider, &account, "req_egress_follow_root").await;
    assert_eq!(affinity.binding_count(), 1);
    cool_both_outlets(&account, "req_follow_cool");

    let child = ordinary(request("req_egress_follow_child"), &[&account]);
    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        provider.execute(session_request("child", &[&account]), child),
    )
    .await
    .expect("follow-only egress rejection must not queue");
    let Err(error) = outcome else {
        panic!("child was admitted")
    };
    assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(error.retry_after(), Some(Duration::from_secs(30)));
    assert!(error.retry_is_prohibited());
    assert_eq!(leases.requests.lock().unwrap().len(), 1);
}

// 等待队列按真实时间重查，本用例不暂停时钟
#[tokio::test]
async fn a_waiting_child_reloads_the_pool_once_while_its_bound_outlets_cool() {
    for cooling in [true, false] {
        let store = Arc::new(MemoryAccountStore::default());
        let bound = seed(
            &store,
            &format!("acct_egress_wait_bound_{cooling}"),
            true,
            group(),
        )
        .await;
        let spare = seed(
            &store,
            &format!("acct_egress_wait_spare_{cooling}"),
            true,
            EgressGroup::default(),
        )
        .await;
        let affinity = Arc::new(MemorySessionAffinity::default());
        let provider = session_provider(
            &store,
            Arc::new(TestLeaseCoordinator::default()),
            affinity.clone(),
        );
        bind_parent(
            &provider,
            &bound,
            &format!("req_egress_wait_root_{cooling}"),
        )
        .await;
        assert_eq!(affinity.binding_count(), 1);
        let child_request = request(format!("req_egress_wait_child_{cooling}"));
        if cooling {
            cool_both_outlets(&bound, &format!("req_egress_wait_cool_{cooling}"));
        } else {
            // 本请求经主出口可能已发送后拨号失败，本 attempt 内该账号不会恢复
            let earlier = ordinary(child_request.clone(), &[&bound]);
            let pinned = plan(&bound, &earlier);
            pinned.mark_possibly_sent();
            fail(&bound, &earlier, &pinned);
        }

        let accounts = [&bound, &spare];
        let child = queued(child_request, &accounts);
        let (full, single) = (store.provider_list_reads(), store.account_reads());
        let waiting = tokio::time::timeout(
            Duration::from_millis(700),
            provider.execute(session_request("child", &accounts), child),
        )
        .await;
        assert!(waiting.is_err(), "cooling={cooling}");
        // 首轮读取完整候选池；冷却只再展开一次，排除不展开，其余重查只读排队账号
        assert_eq!(
            store.provider_list_reads() - full,
            1 + usize::from(cooling),
            "cooling={cooling}"
        );
        assert!(store.account_reads() - single >= 4, "cooling={cooling}");
    }
}

#[tokio::test(start_paused = true)]
async fn quota_exhaustion_is_reported_instead_of_an_egress_retry() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = seed(&store, "acct_egress_selection_exhausted", true, group()).await;
    cool_both_outlets(&account, "req_exhausted_cool");
    let stored = store.account(account.id().as_str()).unwrap();
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: account.id().clone(),
            expected_revision: stored.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None),
        })
        .await
        .unwrap();
    let selector = super::selector(&store, Arc::new(TestLeaseCoordinator::default()));
    let next = ordinary(request("req_egress_exhausted_cooling"), &[&account]);
    assert!(matches!(
        select(&selector, &next).await,
        Err(CredentialSelectionError::QuotaExhausted)
    ));
}
