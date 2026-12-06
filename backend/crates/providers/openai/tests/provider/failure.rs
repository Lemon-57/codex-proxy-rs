//! 验证 OpenAI 上游失败分类、出口恢复与账号评分反馈规则

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, stream};
use gateway_core::account::{
    AccountFeedbackStats, AccountWeight, EgressMember, OutboundProxy, ProviderAccountId,
};
use gateway_core::engine::{
    AccountAttemptContext, AttemptContext, AttemptCoordinator, AttemptRecord, AttemptTransport,
    ExecutionStore, GatewayEngine, IntermediateFailure, ModelRequestFinalization, ModelRequestId,
    NewModelRequest, RecoveryReport, RequestAttemptContext,
    connection::ConnectionBudget,
    provider::{
        EventStream, Provider, ProviderCallMetadata, ProviderRegistry, ProviderRequest,
        ProviderStream,
    },
};
use gateway_core::error::{
    ClientVisibleUpstreamError, OpaqueUpstreamValue, PreDeliveryRetry, ProviderError,
    ProviderErrorKind, StoreError, TransientRetryPolicy,
};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::operation::{
    GenerateRequest, ImageRequest, ImageRequestKind, Operation, ProtocolPayload, RawJsonPayload,
};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::{
    AccountRoutingSnapshot, ConfigRevision, ProviderKind, RoutingContext, RoutingPlan,
    RuntimeSnapshot, UpstreamModelId,
};
use gateway_core::settings::SettingsValues;
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use provider_openai::credential::{ApiKeyProtocol, ResponsesTransport};
use provider_openai::openai_failure_affects_account_score;
use serde_json::json;
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpSocket},
    time::timeout,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::contract::{
    create_account, provider_with_affinity_and_base_url_and_leases, provider_with_base_url,
};
use super::support::{
    WAIT, assert_no_dial, egress_account_scope, proxy_at, reserve_egress, set_egress_members,
};
use crate::support::{
    MemoryAccountStore, MemorySessionAffinity, TestLeaseCoordinator, account_policy,
};

fn sent_error(kind: ProviderErrorKind, code: Option<&str>) -> ProviderError {
    let error = ProviderError::new(kind, UpstreamSendState::Sent);
    match code {
        Some(code) => error.with_upstream_code(OpaqueUpstreamValue::new(code)),
        None => error,
    }
}

fn deliver_error_with_openai_feedback(
    feedback: &Arc<AccountFeedbackStats>,
    provider: &ProviderKind,
    account: &ProviderAccountId,
    error: ProviderError,
) {
    let metadata = ProviderCallMetadata::new(
        provider.clone(),
        UpstreamModelId::new("gpt-5").expect("model"),
        account.clone(),
        UpstreamTransport::new("http_sse").expect("transport"),
    );
    let events: EventStream = Box::pin(stream::iter([Err(error)]));
    let mut provider_stream = ProviderStream::new(metadata, events, ())
        .with_filtered_account_feedback(Arc::clone(feedback), openai_failure_affects_account_score);

    futures::executor::block_on(async {
        assert!(
            provider_stream
                .next()
                .await
                .is_some_and(|event| event.is_err())
        );
    });
}

#[test]
fn account_score_failure_filter_should_accept_capacity_errors_with_scored_reasons() {
    for code in ["server_is_overloaded", "slow_down", "server_error"] {
        let error = sent_error(ProviderErrorKind::Unavailable, Some(code))
            .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                "Selected model is at capacity. Please try a different model.",
                Some("server_error".to_owned()),
                Some("server_error".to_owned()),
            ));
        assert!(openai_failure_affects_account_score(&error));
    }
}

#[test]
fn account_score_failure_filter_should_accept_the_closed_reason_list() {
    for code in [
        "server_is_overloaded",
        "slow_down",
        "rate_limit_exceeded",
        "rate_limit_error",
        "server_error",
        "service_unavailable_error",
    ] {
        let error = sent_error(ProviderErrorKind::Unavailable, Some(code));
        assert!(
            openai_failure_affects_account_score(&error),
            "allowlisted code was rejected: {code}"
        );
    }
}

#[test]
fn account_score_failure_filter_should_normalize_case_and_whitespace() {
    let error = sent_error(ProviderErrorKind::Unavailable, Some("  SERVER_ERROR  "));

    assert!(openai_failure_affects_account_score(&error));
}

#[test]
fn account_score_failure_filter_should_use_a_structured_type_when_code_is_absent() {
    for error_type in [
        "SERVICE_UNAVAILABLE_ERROR",
        "SERVER_IS_OVERLOADED",
        "SLOW_DOWN",
    ] {
        let error = ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
            .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
                "upstream unavailable",
                None,
                Some(error_type.to_owned()),
            ));

        assert!(openai_failure_affects_account_score(&error));
    }
}

#[test]
fn account_score_failure_filter_should_prefer_a_structured_code_over_type() {
    let error = ProviderError::new(ProviderErrorKind::InvalidRequest, UpstreamSendState::Sent)
        .with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "bad request",
            Some("invalid_request".to_owned()),
            Some("server_error".to_owned()),
        ));

    assert!(!openai_failure_affects_account_score(&error));
}

#[test]
fn account_score_failure_filter_should_reject_client_and_unknown_failures() {
    for error in [
        sent_error(ProviderErrorKind::InvalidRequest, Some("invalid_request")),
        sent_error(
            ProviderErrorKind::ContinuationRecoveryRequired,
            Some("previous_response_not_found"),
        ),
        sent_error(ProviderErrorKind::Unsupported, Some("unsupported")),
        sent_error(ProviderErrorKind::Unauthorized, Some("token_expired")),
        sent_error(ProviderErrorKind::QuotaExhausted, Some("quota_exhausted")),
        sent_error(ProviderErrorKind::RateLimited, Some("rate_limit_reached")),
        sent_error(
            ProviderErrorKind::Unavailable,
            Some("internal_server_error"),
        ),
        sent_error(ProviderErrorKind::Unavailable, Some("service_unavailable")),
        sent_error(
            ProviderErrorKind::Transport,
            Some("upstream_transport_error"),
        ),
        sent_error(ProviderErrorKind::Timeout, Some("first_output_timeout")),
        sent_error(
            ProviderErrorKind::Protocol,
            Some("upstream_stream_truncated"),
        ),
        sent_error(
            ProviderErrorKind::Unavailable,
            Some("upstream_empty_response"),
        ),
        sent_error(ProviderErrorKind::Unavailable, Some("new_unknown_reason")),
        sent_error(ProviderErrorKind::Transport, Some("new_unknown_reason")),
        sent_error(ProviderErrorKind::Transport, Some("")),
        ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
            .with_status(503),
    ] {
        assert!(
            !openai_failure_affects_account_score(&error),
            "non-allowlisted failure affected the account score"
        );
    }
}

#[test]
fn account_score_failure_filter_should_reject_internal_kinds_without_a_reason() {
    for kind in [
        ProviderErrorKind::Transport,
        ProviderErrorKind::Timeout,
        ProviderErrorKind::Protocol,
    ] {
        let error = sent_error(kind, None);
        assert!(
            !openai_failure_affects_account_score(&error),
            "unlisted internal failure affected the score: {}",
            kind.as_str()
        );
    }
}

#[test]
fn openai_feedback_should_not_amplify_repeated_client_configuration_errors() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").expect("provider");
    let account = ProviderAccountId::new("acct_usable_account").expect("account");

    for _ in 0..100 {
        deliver_error_with_openai_feedback(
            &feedback,
            &provider,
            &account,
            sent_error(ProviderErrorKind::InvalidRequest, Some("invalid_request")),
        );
    }

    assert_eq!(
        feedback.scheduling_signals(&provider, &account),
        (None, None)
    );
}

#[test]
fn openai_feedback_should_penalize_capacity_rejections_even_with_transient_retry() {
    for code in ["server_is_overloaded", "slow_down"] {
        let feedback = Arc::new(AccountFeedbackStats::default());
        let provider = ProviderKind::new("openai").expect("provider");
        let account = ProviderAccountId::new("acct_overloaded").expect("account");
        let error = sent_error(ProviderErrorKind::UpstreamCapacityUnavailable, Some(code))
            .with_replay_safe()
            .with_transient_retry(
                NonZeroU32::new(3).expect("retry count"),
                Duration::from_millis(500),
                Duration::from_secs(8),
                Duration::ZERO,
                TransientRetryPolicy::RetryThenRotateAccount,
            );

        deliver_error_with_openai_feedback(&feedback, &provider, &account, error);

        assert_eq!(
            feedback.scheduling_signals(&provider, &account).0,
            Some(4_000),
            "capacity rejection should receive the stronger penalty: {code}"
        );
    }
}

#[test]
fn openai_feedback_should_keep_regular_server_error_penalty() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").expect("provider");
    let account = ProviderAccountId::new("acct_server_error").expect("account");

    deliver_error_with_openai_feedback(
        &feedback,
        &provider,
        &account,
        sent_error(ProviderErrorKind::Unavailable, Some("server_error")),
    );

    assert_eq!(
        feedback.scheduling_signals(&provider, &account).0,
        Some(2_000)
    );
}

#[test]
fn openai_feedback_should_ignore_unconfirmed_capacity_rejections() {
    for send_state in [UpstreamSendState::NotSent, UpstreamSendState::Ambiguous] {
        let feedback = Arc::new(AccountFeedbackStats::default());
        let provider = ProviderKind::new("openai").expect("provider");
        let account = ProviderAccountId::new("acct_unconfirmed").expect("account");
        let error = ProviderError::new(ProviderErrorKind::UpstreamCapacityUnavailable, send_state)
            .with_upstream_code(OpaqueUpstreamValue::new("server_is_overloaded"));

        deliver_error_with_openai_feedback(&feedback, &provider, &account, error);

        assert_eq!(
            feedback.scheduling_signals(&provider, &account),
            (None, None)
        );
    }
}

fn opening_context(
    request_id: &str,
    accounts: &[&str],
    budget: ConnectionBudget,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).unwrap(),
            ClientApiKeyId::new("key_egress_behavior").unwrap(),
        )
        .with_lease_metadata(crate::support::request_lease_metadata(
            request_id,
            "key_egress_behavior",
        ))
        .with_connection_budget(budget),
        NonZeroU32::MIN,
        SystemTime::now() + WAIT,
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None)
            .with_account_scope(egress_account_scope(accounts)),
        None,
        CancellationToken::new(),
    )
}

async fn opening_failure(attempt: Result<ProviderStream, ProviderError>) -> ProviderError {
    let mut stream = match attempt {
        Ok(stream) => stream,
        Err(error) => return error,
    };
    while let Some(result) = stream.next().await {
        if let Err(error) = result {
            return error;
        }
    }
    panic!("expected provider failure");
}

fn refused_socket() -> TcpSocket {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket
}

fn image_operation() -> Operation {
    Operation::GenerateImage(ImageRequest::from_raw_json(
        ImageRequestKind::Generation,
        RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{"model":"gpt-image-2.6-flare","prompt":"a tree"}"#),
        )
        .unwrap(),
    ))
}

fn image_plan(operation: &Operation, accounts: &[&str]) -> RoutingPlan {
    let provider = ProviderKind::new("openai").unwrap();
    RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(3, "smart", Default::default(), None, None)
            .with_max_account_rotations(2),
        vec![provider.clone()],
        Vec::new(),
        Vec::new(),
    )
    .unwrap()
    .plan_provider_endpoint(
        &provider,
        None,
        operation,
        egress_account_scope(accounts),
        &RoutingContext::default(),
    )
    .unwrap()
}

#[derive(Default)]
struct ImageAttempts(Mutex<Vec<IntermediateFailure>>);

#[async_trait]
impl ExecutionStore for ImageAttempts {
    async fn create_model_request(&self, _: NewModelRequest) -> Result<(), StoreError> {
        Ok(())
    }

    async fn record_attempt(&self, _: AttemptRecord) -> Result<(), StoreError> {
        Ok(())
    }

    async fn mark_send_state(
        &self,
        _: &ModelRequestId,
        _: UpstreamSendState,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn mark_downstream_committed(
        &self,
        _: &ModelRequestId,
        _: SystemTime,
        _: Option<u16>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn record_client_status(&self, _: &ModelRequestId, _: u16) -> Result<(), StoreError> {
        Ok(())
    }

    async fn record_intermediate_failure(
        &self,
        failure: IntermediateFailure,
    ) -> Result<(), StoreError> {
        self.0.lock().unwrap().push(failure);
        Ok(())
    }

    async fn finalize_model_request(&self, _: ModelRequestFinalization) -> Result<(), StoreError> {
        Ok(())
    }

    async fn recover_expired(&self, _: SystemTime) -> Result<RecoveryReport, StoreError> {
        Ok(RecoveryReport::default())
    }
}

#[tokio::test]
async fn images_rotate_after_a_grouped_member_refuses_tcp() {
    const FIRST: &str = "acct_images_egress_first";
    const BACKUP: &str = "acct_images_egress_backup";
    const REQUEST: &str = "req_images_egress_rotation";
    let store = Arc::new(MemoryAccountStore::default());
    for (id, weight) in [(FIRST, 100), (BACKUP, 1)] {
        create_account(&store, id).await;
        store.set_scheduling(id, None, AccountWeight::new(weight).unwrap());
    }
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    store.set_egress(FIRST, Some(proxy_at(primary.local_addr().unwrap())), None);
    let member = refused_socket();
    let member_proxy = proxy_at(member.local_addr().unwrap());
    let first =
        set_egress_members(&store, FIRST, [EgressMember::new(1, member_proxy.clone())]).await;
    let hold = opening_context(
        "req_hold_images_primary",
        &[FIRST],
        ConnectionBudget::default(),
    );
    let primary_in_flight = reserve_egress(&first, &hold).unwrap();
    assert_eq!(primary_in_flight.position(), 0);

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/images/generations"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"b64_json":"AAEC"}]})),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        upstream.uri(),
        Arc::clone(&leases),
    );
    let registry = ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap();
    let attempts = Arc::new(ImageAttempts::default());
    let coordinator = AttemptCoordinator::new(GatewayEngine::new(attempts.clone(), registry));
    let operation = image_operation();
    let plan = image_plan(&operation, &[FIRST, BACKUP]);
    let now = SystemTime::now();
    let mut session = coordinator
        .start(
            NewModelRequest {
                admission_decision_ms: None,
                id: ModelRequestId::new(REQUEST).unwrap(),
                client_api_key_name_snapshot: None,
                client_api_key_ref: ClientApiKeyId::new("key_egress_behavior").unwrap(),
                config_revision: ConfigRevision::new(1).unwrap(),
                routing: AccountRoutingSnapshot::all(),
                protocol: "openai".to_owned(),
                operation: operation.kind(),
                endpoint: "images/generations".to_owned(),
                client_transport: "http_json".to_owned(),
                requested_model: None,
                client_ip: None,
                user_agent: None,
                reasoning_effort: None,
                reasoning_preset: None,
                request_kind: None,
                subagent_kind: None,
                compact: false,
                continuation: Default::default(),
                image_generation_requested: true,
                started_at: now,
                deadline_at: (now + WAIT).into(),
            },
            operation.clone(),
            plan,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    timeout(WAIT, session.collect_uncommitted())
        .await
        .unwrap()
        .unwrap();
    session.commit_downstream(Some(200)).await.unwrap();
    upstream.verify().await;
    let failures = std::mem::take(&mut *attempts.0.lock().unwrap());
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure.account_id.as_ref(), Some(first.id()));
    assert_eq!(failure.error.send_state(), UpstreamSendState::NotSent);
    assert!(failure.error.pre_delivery_retry().is_none());
    assert_eq!(
        failure.error.unreachable_proxy(),
        Some(&member_proxy.dial_endpoint())
    );
    assert_eq!(
        leases
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.account_id().as_str())
            .collect::<Vec<_>>(),
        [FIRST, BACKUP],
    );

    let restored_member = member.listen(8).unwrap();
    let same_request = opening_context(REQUEST, &[FIRST], ConnectionBudget::default());
    let pinned = reserve_egress(&first, &same_request).unwrap_err();
    assert_eq!(
        pinned.diagnostic().unwrap().code(),
        Some("egress_pinned_unavailable")
    );
    let plan = image_plan(&operation, &[FIRST]);
    let retry = ProviderRequest::new(operation, plan.candidates()[0].clone());
    let failure = timeout(WAIT, async {
        opening_failure(provider.execute(retry, same_request).await).await
    })
    .await
    .unwrap();
    assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
    // 主出口仍有在途，新请求只在成员计入冷却时选主出口
    let fresh = opening_context(
        "req_images_after_member_failure",
        &[FIRST],
        ConnectionBudget::default(),
    );
    assert_eq!(reserve_egress(&first, &fresh).unwrap().position(), 0);
    assert_no_dial(&restored_member).await;
    assert_no_dial(&primary).await;
    drop(primary_in_flight);
}

#[tokio::test]
async fn ungrouped_images_preserve_the_connection_failure_mapping() {
    const ACCOUNT: &str = "acct_images_egress_legacy";
    let socket = refused_socket();
    let proxy = proxy_at(socket.local_addr().unwrap());
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT).await;
    store.set_egress(ACCOUNT, Some(proxy.clone()), None);
    let provider = provider_with_base_url(&store, "http://127.0.0.1:9".to_owned());
    let operation = image_operation();
    let plan = image_plan(&operation, &[ACCOUNT]);
    let attempt = opening_context(
        "req_images_legacy_proxy",
        &[ACCOUNT],
        ConnectionBudget::default(),
    );
    let failure = timeout(WAIT, async {
        opening_failure(
            provider
                .execute(
                    ProviderRequest::new(operation, plan.candidates()[0].clone()),
                    attempt,
                )
                .await,
        )
        .await
    })
    .await
    .unwrap();
    assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
    assert_eq!(failure.unreachable_proxy(), Some(&proxy.dial_endpoint()));
    // JSON 打开失败沿用 HttpJson 分类，由 Core 的普通策略决定换号
    assert!(failure.pre_delivery_retry().is_none());
    assert!(!failure.retry_is_prohibited());
}

#[tokio::test]
async fn responses_http_skips_same_account_retry_only_for_grouped_unreachable_egress() {
    for (grouped, refused) in [(true, true), (true, false), (false, true)] {
        let account = format!("acct_http_group_{grouped}_refused_{refused}");
        let socket = refused_socket();
        let address = socket.local_addr().unwrap();
        let (listener, _bound_socket) = if refused {
            (None, Some(socket))
        } else {
            (Some(socket.listen(8).unwrap()), None)
        };
        let scheme = if refused { "http" } else { "socks5h" };
        let proxy = OutboundProxy::parse(&format!("{scheme}://{address}")).unwrap();
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, &account).await;
        store.set_egress(&account, Some(proxy.clone()), None);
        if grouped {
            set_egress_members(&store, &account, []).await;
        }
        let provider = provider_with_base_url(&store, "http://127.0.0.1:9".to_owned());
        let request = crate::admin::initialized_provider_request(
            Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(
                    "openai",
                    json!({"model":"gpt-5.4","input":"hello"})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .unwrap(),
            )),
            &account,
        );
        let attempt = opening_context(
            &format!("req_http_group_{grouped}_refused_{refused}"),
            &[&account],
            ConnectionBudget::default(),
        )
        .with_transport(AttemptTransport::Fallback);
        let peer = async {
            if let Some(listener) = listener {
                // TCP 已通，SOCKS 协商失败仍允许在本出口执行基线连接重试
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut greeting = [0; 3];
                tcp.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting[0], 5);
            }
        };
        let (failure, ()) = timeout(WAIT, async {
            tokio::join!(
                async { opening_failure(provider.execute(request, attempt).await).await },
                peer
            )
        })
        .await
        .unwrap();
        assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
        assert_eq!(
            failure.unreachable_proxy().cloned(),
            refused.then(|| proxy.dial_endpoint())
        );
        if grouped && refused {
            assert!(failure.pre_delivery_retry().is_none());
        } else {
            assert!(matches!(
                failure.pre_delivery_retry(),
                Some(PreDeliveryRetry::SameAccountConnectionRetry {
                    transport: AttemptTransport::Fallback
                })
            ));
        }
    }
}

async fn grouped_messages_failure(budget: ConnectionBudget, request_id: &str) -> ProviderError {
    let account = format!("acct_{request_id}");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let member = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = proxy_at(listener.local_addr().unwrap());
    let store = Arc::new(MemoryAccountStore::default());
    let base_url = "http://127.0.0.1:9".to_owned();
    // 生产成员只发给 OAuth，合成 API Key 账号用来覆盖 Messages 的共用传输映射
    store
        .seed_api_key_for_protocol(
            &account,
            base_url.clone(),
            ResponsesTransport::Http,
            ApiKeyProtocol::Messages,
        )
        .await;
    store.set_egress(&account, Some(proxy), None);
    set_egress_members(
        &store,
        &account,
        [EgressMember::new(1, proxy_at(member.local_addr().unwrap()))],
    )
    .await;
    let request = crate::admin::initialized_provider_request(
        Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "anthropic",
                json!({"model":"gpt-5.4","max_tokens":32,"messages":[{"role":"user","content":"hello"}]})
                    .as_object().unwrap().clone(),
            ).unwrap(),
        )),
        &account,
    );
    let provider = provider_with_base_url(&store, base_url);
    let attempt = opening_context(request_id, &[&account], budget);
    let failure = timeout(WAIT, async {
        opening_failure(provider.execute(request, attempt).await).await
    })
    .await
    .unwrap();
    assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
    assert!(failure.unreachable_proxy().is_none());
    assert_no_dial(&listener).await;
    assert_no_dial(&member).await;
    failure
}

#[tokio::test]
async fn grouped_messages_connection_budget_exhaustion_is_not_sent() {
    let budget = ConnectionBudget::default();
    for _ in 0..budget.remaining_openings() {
        budget.begin().unwrap();
    }
    let failure = grouped_messages_failure(budget, "req_messages_egress_budget").await;
    assert_eq!(failure.kind(), ProviderErrorKind::Timeout);
    assert!(matches!(
        failure.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountConnectionRetry {
            transport: AttemptTransport::Fallback
        })
    ));
}

pub(crate) async fn assert_grouped_messages_admission_rejection_is_not_sent() {
    let failure =
        grouped_messages_failure(ConnectionBudget::default(), "req_messages_egress_admission")
            .await;
    assert_eq!(
        failure.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(
        failure.diagnostic().unwrap().code(),
        Some("local_connection_capacity")
    );
    assert!(failure.pre_delivery_retry().is_none());
}
