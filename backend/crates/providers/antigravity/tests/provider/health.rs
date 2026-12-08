use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use futures::TryStreamExt;
use gateway_core::{
    account::{AccountErrorReason, ProviderAccountId},
    engine::{
        AttemptCoordinator, AttemptRecord, EngineError, ExecutionStore, GatewayEngine,
        IntermediateFailure, ModelRequestFinalization, ModelRequestId, NewModelRequest,
        RecoveryReport,
        provider::{Provider, ProviderRegistry},
    },
    error::{
        GatewayError, GatewayErrorKind, ProviderError, ProviderErrorKind, RawUpstreamError,
        StoreError,
    },
    event::GatewayEvent,
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    routing::{AccountRoutingSnapshot, ConfigRevision, PublicModelId},
    upstream::UpstreamSendState,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, path},
};

use super::execution::{HEALTH_H1, HEALTH_H2, HEALTH_H3};
use crate::{
    support::{Fixture, context, generation_plan, request},
    transport::health::classify_generation,
};

#[path = "../../src/provider/health.rs"]
mod evidence;

#[test]
fn h3_confirmation_expires_and_requires_post_strike_model_success_when_accounts_disagree() {
    let mut evidence = evidence::HealthEvidence::default();
    let now = Instant::now();
    let primary = ProviderAccountId::new("acct_a").unwrap();
    let secondary = ProviderAccountId::new("acct_b").unwrap();
    let s1 = evidence::next_send_seq();
    let s2 = evidence::next_send_seq();
    assert!(s2 > s1);
    assert!(!evidence.strike("healthy", &primary, s1, now));
    assert!(evidence.strike("healthy", &primary, s2, now));

    // Sudden model removal after an earlier 200 must not mark every account H3.
    evidence.success("removed", &primary, 10, now);
    assert!(!evidence.strike("removed", &primary, 11, now));
    assert!(!evidence.strike("removed", &secondary, 12, now));
    assert!(!evidence.strike("removed", &primary, 13, now));
    assert!(!evidence.strike("removed", &secondary, 14, now));

    // Late 200 from an in-flight request sent BEFORE removal (seq 20) finishing AFTER
    // post-removal 404s (seq 21, 22) must never advance baseline or confirm H3.
    assert!(!evidence.strike("inflight-removed", &primary, 21, now));
    assert!(!evidence.strike("inflight-removed", &secondary, 22, now));
    evidence.success("inflight-removed", &secondary, 20, now);
    assert!(!evidence.strike("inflight-removed", &primary, 23, now));
    assert!(!evidence.strike("inflight-removed", &secondary, 24, now));

    assert!(!evidence.strike("suspect", &primary, 30, now));
    assert!(!evidence.strike("suspect", &secondary, 31, now));
    assert!(!evidence.strike("suspect", &primary, 32, now));
    evidence.success("other-model", &secondary, 33, now);
    assert!(!evidence.strike("suspect", &secondary, 34, now));
    evidence.success("suspect", &secondary, 35, now);
    assert!(evidence.strike("suspect", &primary, 36, now));

    let later = now + Duration::from_secs(599);
    assert!(evidence.strike("suspect", &primary, 37, later));
    assert!(!evidence.strike("suspect", &secondary, 38, later));
    assert!(!evidence.strike("suspect", &primary, 39, later + Duration::from_secs(1)));
    assert!(!evidence.strike("healthy", &primary, 40, later + Duration::from_secs(1)));
}

#[test]
fn incomplete_errors_are_ignored_and_multibyte_messages_keep_only_safe_links() {
    let upstream = |body| {
        ProviderError::new(ProviderErrorKind::PermissionDenied, UpstreamSendState::Sent)
            .with_status(403)
            .with_raw_upstream_error(body)
    };
    let incomplete = upstream(RawUpstreamError::new(HEALTH_H1).incomplete());
    assert!(classify_generation("oauth", &incomplete, "fixture-model", &[]).is_none());

    let mut doc: serde_json::Value = serde_json::from_str(HEALTH_H1).unwrap();
    doc["error"]["message"] = "用".repeat(600).into();
    let link = format!("https://forms.gle/{}", "x".repeat(350));
    doc["error"]["details"][0]["metadata"]["appeal_url"] = link.clone().into();
    let error = upstream(RawUpstreamError::new(doc.to_string()));
    let failure = classify_generation("oauth", &error, "fixture-model", &[]).unwrap();
    assert_eq!(failure.reason, AccountErrorReason::AccountBanned);
    assert!(failure.message.len() > 500);
    assert_eq!(failure.message.chars().count(), 500);
    assert!(failure.message.ends_with(&format!(" Appeal: {link}")));
    assert!(std::str::from_utf8(failure.message.as_bytes()).is_ok());

    for (port, accepted) in [("", true), (":443", true), (":444", false)] {
        let doc = HEALTH_H2.replace(
            "accounts.google.com/",
            &format!("accounts.google.com{port}/"),
        );
        let failure = classify_generation(
            "oauth",
            &upstream(RawUpstreamError::new(doc)),
            "fixture-model",
            &[],
        )
        .unwrap();
        assert_eq!(
            failure
                .message
                .contains(" Verify: https://accounts.google.com/"),
            accepted
        );
    }
}

#[tokio::test]
async fn rollout_gate_blocks_single_observation_marks_when_closed_and_allows_when_open() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let enable = dir.path().join("enable-health-marks");
    let fixture = Fixture::with_health_gate(&server.uri(), enable.clone());
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(403).set_body_raw(HEALTH_H1, "application/json"))
        .expect(2)
        .mount(&server)
        .await;
    for attempt in 1..=2 {
        let error = fixture
            .provider
            .clone()
            .execute(
                request(false),
                context(
                    crate::profile::Selection::default()
                        .resolve("2.34.0", None)
                        .frozen(),
                    CancellationToken::new(),
                ),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::PermissionDenied);
        assert!(error.replay_is_safe());
        if attempt == 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(fixture.store.primary().account().last_error_reason(), None);
            std::fs::write(&enable, []).unwrap();
        }
    }
    fixture
        .store
        .primary()
        .wait_for_health(Some(AccountErrorReason::AccountBanned))
        .await;
    server.verify().await;
}

#[tokio::test]
async fn real_provider_rotates_each_health_class_and_preserves_h3_on_exhaustion() {
    const GENERATE: &str = "/v1internal:generateContent";
    const OK: &str = r#"{"response":{"candidates":[{"content":{"parts":[{"text":"standby completed"}]},"finishReason":"STOP"}]}}"#;
    for (status, body, standby) in [
        (403, HEALTH_H1, (200, OK)),
        (403, HEALTH_H2, (200, OK)),
        (404, HEALTH_H3, (200, OK)),
        (404, HEALTH_H3, (404, HEALTH_H3)),
    ] {
        let server = MockServer::start().await;
        let fixture = Fixture::with_two_accounts(&server.uri());
        for (token, (status, body)) in [
            ("Bearer fixture-access", (status, body)),
            ("Bearer standby-access", standby),
        ] {
            Mock::given(path(GENERATE))
                .and(header("authorization", token))
                .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
                .expect(1)
                .mount(&server)
                .await;
        }
        let mut registry = ProviderRegistry::builder();
        registry.register(fixture.provider.clone()).unwrap();
        let coordinator =
            AttemptCoordinator::new(GatewayEngine::new(Arc::new(RequestLog), registry.build()));
        let (operation, plan) = generation_plan(false, fixture.store.account_scope());
        let now = SystemTime::now();
        let mut session = coordinator
            .start(
                NewModelRequest {
                    id: ModelRequestId::new("req_health_rotation").unwrap(),
                    client_api_key_ref: ClientApiKeyId::new("key_fixture").unwrap(),
                    client_api_key_name_snapshot: None,
                    config_revision: ConfigRevision::new(1).unwrap(),
                    routing: AccountRoutingSnapshot::all(),
                    protocol: "genai".into(),
                    operation: operation.kind(),
                    endpoint: "generateContent".into(),
                    client_transport: "http_json".into(),
                    requested_model: Some(PublicModelId::new("fixture-model").unwrap()),
                    client_ip: None,
                    user_agent: None,
                    reasoning_effort: None,
                    reasoning_preset: None,
                    request_kind: None,
                    subagent_kind: None,
                    compact: false,
                    continuation: Default::default(),
                    image_generation_requested: false,
                    admission_decision_ms: None,
                    started_at: now,
                    deadline_at: (now + Duration::from_secs(15)).into(),
                },
                operation,
                plan,
                None,
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let result = session.collect_uncommitted().await;
        if standby.0 == 200 {
            assert!(
                result
                    .unwrap()
                    .iter()
                    .flat_map(|event| event.canonical_facts())
                    .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
            );
        } else {
            let EngineError::Provider(error) = result.unwrap_err() else {
                panic!("expected exhausted H3")
            };
            assert_eq!(error.upstream_status(), Some(404));
            let response = GatewayError::from_provider(&error);
            assert_eq!(response.kind(), GatewayErrorKind::UpstreamUnavailable);
            assert_eq!(
                response.safe_message(),
                "The upstream account does not have permission for this request."
            );
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers["authorization"],
            "Bearer fixture-access"
        );
        assert_eq!(
            requests[1].headers["authorization"],
            "Bearer standby-access"
        );
        server.verify().await;
    }
}

struct RequestLog;

#[async_trait::async_trait]
impl ExecutionStore for RequestLog {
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
    async fn record_intermediate_failure(&self, _: IntermediateFailure) -> Result<(), StoreError> {
        Ok(())
    }
    async fn finalize_model_request(&self, _: ModelRequestFinalization) -> Result<(), StoreError> {
        Ok(())
    }
    async fn recover_expired(&self, _: SystemTime) -> Result<RecoveryReport, StoreError> {
        unreachable!()
    }
}
