//! 真实 Provider 的发送时机、画像、取消与错误诊断合同

use crate::{
    profile::{Selection, object},
    support::{Fixture, context, request},
};
use futures::{StreamExt, TryStreamExt};
use gateway_core::{
    account::{
        AccountSelectionPolicy, CredentialState, OpaqueProviderData, QuotaState, RotationStrategy,
    },
    engine::{
        AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
        probe::AccountProbeTarget, provider::Provider,
    },
    error::ProviderErrorKind,
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    routing::ProviderKind,
    upstream::UpstreamSendState,
};
use serde_json::json;
use std::{
    num::NonZeroU32,
    sync::atomic::Ordering,
    time::{Duration, SystemTime},
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

pub(super) fn frozen_profile() -> OpaqueProviderData {
    Selection::parse(&object(json!({"client":"cli","platform":"linux","versionMode":"fixed","clientVersion":"1.5.14","arch":null}))).unwrap().resolve("9.9.9", None).frozen()
}

async fn released(fixture: &Fixture) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.store.active_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stream releases its account lease");
}

#[tokio::test]
async fn returning_and_dropping_unpolled_stream_never_sends_and_releases_lease() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(fixture.store.active_leases(), 1);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    drop(stream);
    released(&fixture).await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn polling_sends_the_frozen_profile_and_authorized_credential() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1internal:generateContent"))
        .and(header("authorization", "Bearer fixture-access"))
        .and(header("user-agent", "antigravity/cli/1.5.14 (aidev_client; os_type=linux; arch=amd64; auth_method=consumer)"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{"responseId":"fixture-response","candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}})))
        .expect(1).mount(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let events = stream.try_collect::<Vec<_>>().await.unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    released(&fixture).await;
}

#[tokio::test]
async fn cancellation_before_poll_does_not_send_or_leak_the_lease() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let cancellation = CancellationToken::new();
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), cancellation.clone()),
        )
        .await
        .unwrap();
    cancellation.cancel();
    let error = stream.next().await.unwrap().expect_err("cancelled stream");
    assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    drop(stream);
    released(&fixture).await;
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn upstream_rejections_preserve_status_without_exposing_sensitive_diagnostics() {
    for (status, kind, body, has_details) in [
        (
            401,
            ProviderErrorKind::Unauthorized,
            "upstream-sensitive rejection",
            true,
        ),
        (
            429,
            ProviderErrorKind::RateLimited,
            "upstream-sensitive throttle",
            true,
        ),
        (
            429,
            ProviderErrorKind::RateLimited,
            "access_token=fixture-access",
            false,
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let stream = fixture
            .provider
            .clone()
            .execute(
                request(false),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        let error = stream
            .try_collect::<Vec<_>>()
            .await
            .expect_err("upstream rejection");
        assert_eq!(error.kind(), kind);
        assert_eq!(fixture.store.expired.load(Ordering::SeqCst), status == 401);
        assert_eq!(error.upstream_status(), Some(status));
        assert_eq!(error.send_state(), UpstreamSendState::Sent);
        let ordinary = format!("{error:?} {error}");
        assert!(!ordinary.contains("upstream-sensitive"));
        assert!(!ordinary.contains("fixture-access"));
        let details = error.error_details().unwrap_or_default();
        assert_eq!(details.contains("upstream-sensitive"), has_details);
        assert!(!details.contains("fixture-access"));
        released(&fixture).await;
    }
}

fn diagnostic_context(target: AccountProbeTarget) -> AttemptContext {
    let request_context = RequestAttemptContext::new(
        ModelRequestId::new("req_probe").unwrap(),
        ClientApiKeyId::new("key_probe").unwrap(),
    );
    AttemptContext::new(
        request_context,
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(5),
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        AccountAttemptContext::diagnostic(Default::default(), target, None),
        None,
        CancellationToken::new(),
    )
}

async fn mock_project(upstream: &MockServer) {
    Mock::given(path("/v1internal:loadCodeAssist"))
        .and(header("authorization", "Bearer fixture-access"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"cloudaicompanionProject":"probe-project"})),
        )
        .expect(1)
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn catalog_metadata_and_groups_preserve_declared_members_for_generation() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{
            AgentModelListing, ConfigRevision, ProviderModel, PublicModelId, RoutingContext,
            RuntimeSnapshot,
        },
        settings::SettingsValues,
    };
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    *fixture.store.primary().catalog.lock().unwrap() = None;
    mock_project(&upstream).await;
    Mock::given(path("/v1internal:fetchAvailableModels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models": {
                "gemini-4-hydrogen-medium": {"displayName":"Hydrogen Medium","maxTokens":1048576,"maxOutputTokens":65536,"supportsImages":true,"tagDescription":"Leaving on Nov 30."},
                "gemini-4-hydrogen-high": {"displayName":"Hydrogen High","maxTokens":900000,"maxOutputTokens":262144,"supportsImages":true,"tagDescription":"Leaving on Nov 30."},
                "gemini-4-hydrogen-sonar": {"displayName":"Hydrogen Sonar"},
                "gemini-3.1-flash-image": {"displayName":"Image"}
            },
            "imageGenerationModelIds": ["gemini-3.1-flash-image"],
            "agentModelSorts": [{"groups": [
                {"modelIds":["gemini-4-hydrogen-medium"]},
                {"modelIds":["gemini-4-hydrogen-high","gemini-4-hydrogen-medium","absent"]}
            ]}],
            "groupedModels": {
                "gemini-4-hydrogen": {"displayName":"Gemini 4 Hydrogen","supportedThinkingLevels":[
                    {"thinkingSuffix":"MEDIUM"}, {"thinkingSuffix":"high"},
                    {"thinkingSuffix":"low"}, {"thinkingSuffix":"../sonar"}
                ]},
                "unknown-family": {"supportedThinkingLevels":[{"thinkingSuffix":"medium"}]}
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    let kind = ProviderKind::new("antigravity").unwrap();
    let models = fixture.provider.query_model_capabilities().await.unwrap();
    assert_eq!(models.len(), 5);
    let group = models
        .iter()
        .find(|model| model.upstream_model().as_str() == "gemini-4-hydrogen")
        .unwrap();
    assert!(models.iter().all(|entry| entry.presentation().is_none()));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![kind.clone()],
        models
            .iter()
            .map(|model| {
                ProviderModel::new(
                    kind.clone(),
                    model.upstream_model().clone(),
                    model.capabilities().clone(),
                )
            })
            .collect(),
        vec![],
    )
    .unwrap();
    let discovery = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("genai", Default::default()).unwrap(),
        )
        .requiring_native_protocol(),
    );
    let entries = snapshot.model_metadata_for_operation(&fixture.store.account_scope(), &discovery);
    assert_eq!(
        entries
            .iter()
            .map(|entry| (
                entry.model.as_str(),
                &entry.sources[0].metadata.unwrap().agent_listing,
            ))
            .collect::<Vec<_>>(),
        [
            (
                "gemini-3.1-flash-image",
                &AgentModelListing::Listed {
                    order: 3,
                    display_name: "Image".into(),
                }
            ),
            (
                "gemini-4-hydrogen-high",
                &AgentModelListing::Listed {
                    order: 1,
                    display_name: "Hydrogen High".into(),
                }
            ),
            (
                "gemini-4-hydrogen-medium",
                &AgentModelListing::Listed {
                    order: 0,
                    display_name: "Hydrogen Medium".into(),
                }
            ),
            ("gemini-4-hydrogen-sonar", &AgentModelListing::Hidden),
        ]
    );
    for stream in [false, true] {
        let response = json!({"response":{"candidates":[{"content":{"parts":[{"text":"OK"}]},"finishReason":"STOP"}]}});
        let path_name = if stream {
            "/v1internal:streamGenerateContent"
        } else {
            "/v1internal:generateContent"
        };
        let template = if stream {
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {response}\n\n"), "text/event-stream")
        } else {
            ResponseTemplate::new(200).set_body_json(response)
        };
        Mock::given(path(path_name))
            .and(body_partial_json(json!({"model":"gemini-4-hydrogen-medium", "project":"probe-project", "request":{"generationConfig":{"maxOutputTokens":65536,"thinkingConfig":{"thinkingLevel":"MEDIUM","includeThoughts":true}}}})))
            .respond_with(template).expect(1).mount(&upstream).await;
        let body = json!({"contents":[{"role":"user","parts":[{"text":"Reply only OK."}]}],"generationConfig":{"maxOutputTokens":65536,"thinkingConfig":{"thinkingLevel":"MEDIUM","includeThoughts":true}}});
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(json!({"stream":stream}).as_object().unwrap().clone()),
            )
            .requiring_native_protocol(),
        );
        let plan = snapshot
            .plan(
                &PublicModelId::new("gemini-4-hydrogen").unwrap(),
                &operation,
                fixture.store.account_scope(),
                &RoutingContext::default(),
            )
            .unwrap();
        let request = ProviderRequest::new(operation, plan.candidates()[0].clone());
        let events = fixture
            .provider
            .clone()
            .execute(request, context(frozen_profile(), CancellationToken::new()))
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert!(events.iter().any(|event| event.has_client_event()));
        released(&fixture).await;
    }
    Mock::given(path("/v1internal:streamGenerateContent"))
        .and(body_partial_json(json!({"model":"gemini-4-hydrogen-high","request":{"contents":[
            {"role":"user","parts":[{"inlineData":{"mimeType":"image/png","data":"AA=="}}]},
            {"role":"model","parts":[{"functionCall":{"name":"capture","id":"c","args":{}}}]},
            {"role":"user","parts":[{"functionResponse":{"name":"capture","id":"c","response":{"output":"ok"},"parts":[{"inlineData":{"mimeType":"image/png","data":"AQ=="}}]}}]}
        ]}})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}]}}\n\n",
            "text/event-stream",
        )).expect(1).mount(&upstream).await;
    let body = json!({"model":group.upstream_model().as_str(),"stream":true,"messages":[
        {"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]},
        {"role":"assistant","tool_calls":[{"id":"c","type":"function","function":{"name":"capture","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"c","content":[{"type":"text","text":"ok"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AQ=="}}]}
    ],"reasoning_effort":"high"});
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
            .unwrap(),
    ));
    let plan = snapshot
        .plan(
            &PublicModelId::new(group.upstream_model().as_str()).unwrap(),
            &operation,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        )
        .unwrap();
    let events = fixture
        .provider
        .clone()
        .execute(
            ProviderRequest::new(operation, plan.candidates()[0].clone()),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .any(|fact| matches!(fact, gateway_core::event::GatewayEvent::Completed(_)))
    );
    released(&fixture).await;
}

#[tokio::test]
async fn disabled_account_probe_discovers_its_own_project_on_first_poll() {
    let upstream = MockServer::start().await;
    mock_project(&upstream).await;
    Mock::given(path("/v1internal:generateContent"))
        .and(header("authorization", "Bearer fixture-access"))
        .and(body_partial_json(json!({"model":"fixture-model","project":"probe-project"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}})))
        .expect(1).mount(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    let selected = {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        loaded.account = loaded.account.clone().with_account_facts(
            false,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
        loaded.account.id().clone()
    };
    fixture.store.primary().catalog.lock().unwrap().take();
    assert!(
        fixture
            .provider
            .query_model_capabilities()
            .await
            .unwrap()
            .is_empty()
    );
    let ordinary = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await;
    assert!(matches!(ordinary, Err(error) if error.kind() == ProviderErrorKind::NoEligibleAccount));

    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            diagnostic_context(AccountProbeTarget::ConnectionTest(selected.clone())),
        )
        .await
        .unwrap();
    assert_eq!(stream.metadata().provider_account_id(), &selected);
    assert_eq!(fixture.store.active_leases(), 1);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let events = stream.try_collect::<Vec<_>>().await.unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    released(&fixture).await;
}

#[tokio::test]
async fn connection_probe_reports_google_rejection_without_verification_links() {
    let details = json!([{
        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
        "reason": "VALIDATION_REQUIRED",
        "metadata": {"validation_error_message": "Complete SMS verification.", "validation_url": "https://accounts.example.test/verify?nonce=private"}
    }]);
    for (status, body, reason, message) in [
        (401, json!({}), None, None),
        (
            403,
            json!({"error":{"status":"PERMISSION_DENIED","message":"Access denied."}}),
            None,
            Some("Access denied."),
        ),
        (
            403,
            json!({"error":{"status":"PERMISSION_DENIED","message":"Verify your account to continue.","details":details}}),
            Some("VALIDATION_REQUIRED"),
            Some("Complete SMS verification."),
        ),
        (
            403,
            json!({"error":{"message":"fixture-access","details":details}}),
            None,
            None,
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(path("/v1internal:loadCodeAssist"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let account = fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .id()
            .clone();
        let error = fixture
            .provider
            .clone()
            .execute(
                request(false),
                diagnostic_context(AccountProbeTarget::ConnectionTest(account)),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .expect_err("Google rejected the project lookup");
        assert_eq!(error.upstream_status(), Some(status));
        let visible = error.client_visible_upstream_error();
        assert_eq!(visible.and_then(|e| e.code()), reason);
        assert_eq!(visible.map(|e| e.message()), message);
        assert_eq!(
            visible.and_then(|e| e.error_type()),
            message.map(|_| "PERMISSION_DENIED")
        );
        assert!(error.client_visible_upstream_response().is_none());
        released(&fixture).await;
    }
}

#[tokio::test]
async fn recovery_probe_does_not_mutate_credentials_cooldowns_or_scheduling_feedback() {
    for (status, kind) in [
        (401, ProviderErrorKind::Unauthorized),
        (403, ProviderErrorKind::PermissionDenied),
        (429, ProviderErrorKind::RateLimited),
    ] {
        let upstream = MockServer::start().await;
        mock_project(&upstream).await;
        Mock::given(path("/v1internal:generateContent"))
            .and(body_partial_json(json!({"project":"probe-project"})))
            .respond_with(ResponseTemplate::new(status).insert_header("retry-after", "30").set_body_json(if status == 403 {json!({"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}]}})} else {json!({})}))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let account = fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .id()
            .clone();
        let probe = diagnostic_context(AccountProbeTarget::FreezeRecovery(account.clone()));
        let stream = fixture
            .provider
            .clone()
            .execute(request(false), probe)
            .await
            .unwrap();
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.upstream_status(), Some(status));
        assert!(!fixture.store.expired.load(Ordering::SeqCst));
        assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
        assert_eq!(
            fixture
                .store
                .primary()
                .loaded
                .lock()
                .unwrap()
                .account
                .credential_state(),
            CredentialState::Ready
        );
        assert_eq!(
            fixture
                .feedback
                .scheduling_signals(&ProviderKind::new("antigravity").unwrap(), &account),
            (None, None)
        );
        released(&fixture).await;
    }
}

#[tokio::test]
async fn native_json_and_sse_meter_final_usage_with_requested_model_prices() {
    use gateway_core::{
        engine::{ModelRequestId, RequestAttemptContext},
        event::{EventSequenceValidator, GatewayEvent},
        policy::ClientApiKeyId,
    };
    use std::{collections::BTreeMap, sync::Arc};

    for streaming in [false, true] {
        let upstream = MockServer::start().await;
        let response = json!({
            "modelVersion": "different-returned-version",
            "candidates": [{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],
            "usageMetadata": {
                "promptTokenCount":100,"toolUsePromptTokenCount":10,
                "cachedContentTokenCount":20,"candidatesTokenCount":10,
                "thoughtsTokenCount":30,"totalTokenCount":150
            }
        });
        let (route, body, content_type) = if streaming {
            (
                "/v1internal:streamGenerateContent",
                format!(
                    "data: {}\n\ndata: {}\n\n",
                    json!({"response":{"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":6,"thoughtsTokenCount":10}}}),
                    json!({"response":response})
                ),
                "text/event-stream",
            )
        } else {
            (
                "/v1internal:generateContent",
                json!({"response":response}).to_string(),
                "application/json",
            )
        };
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, content_type))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let attempt = RequestAttemptContext::new(
            ModelRequestId::new("req_fixture").unwrap(),
            ClientApiKeyId::new("key_fixture").unwrap(),
        )
        .with_request_profile(Some(frozen_profile()))
        .with_pricing(Arc::new(BTreeMap::from([(
            "antigravity".into(),
            BTreeMap::from([("fixture-model".into(), crate::billing_tests::pricing())]),
        )])));
        let events = fixture
            .provider
            .clone()
            .execute(
                request(streaming),
                crate::support::context_with_request(attempt, CancellationToken::new()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let mut validator = EventSequenceValidator::default();
        let mut costs = Vec::new();
        let mut observed = None;
        for fact in events.iter().flat_map(|event| event.canonical_facts()) {
            validator.observe(fact).unwrap();
            match fact {
                GatewayEvent::CalculatedCost(cost) => costs.push(cost),
                GatewayEvent::Usage(usage) => observed = Some(usage),
                _ => {}
            }
        }
        assert_eq!(costs.len(), 1);
        assert_eq!(costs[0].total().amount().canonical(), "0.000765");
        let recalculated = crate::billing::calculate(
            "unknown-model",
            observed.unwrap(),
            Some(&crate::billing_tests::pricing()),
        )
        .unwrap();
        assert_eq!(costs[0].total(), recalculated.total_amount());
        assert_eq!(observed.unwrap().reasoning_output_tokens, Some(30));
        assert_eq!(observed.unwrap().output_tokens, Some(40));
        released(&fixture).await;
    }
}

#[tokio::test]
async fn rate_limit_feedback_uses_model_scope_and_the_full_upstream_retry_delay() {
    let upstream = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent")).respond_with(ResponseTemplate::new(429)
        .insert_header("retry-after", "2")
        .set_body_json(json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"90000.125s"}]}})))
        .expect(1).mount(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    let started = std::time::SystemTime::now();
    let stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
    assert_eq!(error.retry_after(), Some(Duration::from_millis(90_000_125)));
    {
        let values = fixture.store.cooldowns.lock().unwrap();
        assert_eq!(values.len(), 1);
        assert_eq!(
            values[0].scope(),
            &gateway_core::provider_ports::ProviderCooldownScope::upstream_model(
                gateway_core::routing::UpstreamModelId::new("fixture-model").unwrap()
            )
        );
        assert!(values[0].until() >= started + Duration::from_secs(90_000));
    }
    released(&fixture).await;
    assert!(!fixture.store.expired.load(Ordering::SeqCst));
    let blocked = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await;
    assert!(matches!(blocked, Err(e) if e.kind() == ProviderErrorKind::NoEligibleAccount));
}

#[tokio::test]
async fn other_native_harnesses_are_rejected_without_synthetic_prewarm_or_account_selection() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    for (protocol, body) in [
        (
            "openai",
            json!({"model":"fixture-model","generate":false,"input":[]}),
        ),
        (
            "openai",
            json!({"model":"fixture-model","previous_response_id":"foreign","input":[]}),
        ),
        (
            "anthropic",
            json!({"model":"fixture-model","messages":[{"role":"user","content":"hello"}]}),
        ),
    ] {
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(protocol, body.as_object().unwrap().clone()).unwrap(),
        ));
        assert!(
            fixture
                .provider
                .local_websocket_prewarm(&operation, &ModelRequestId::new("req_foreign").unwrap())
                .is_none()
        );
        let error = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, request(false).candidate().clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .err()
            .expect("foreign native harness cannot be translated");
        assert_eq!(error.kind(), ProviderErrorKind::Unsupported);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(error.continuation_recovery_disposition().is_none());
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
    assert_eq!(fixture.store.scheduling_reads.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn chat_direct_genai_keeps_json_sse_usage_and_releases_the_native_lease() {
    use gateway_core::{
        engine::{execution::ClientTransport, provider::ProviderRequest},
        event::GatewayEvent,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1internal:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(concat!(
            "data: {\"response\":{\"responseId\":\"r\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}}\n\n",
            "data: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":2}}}\n\n"
        ),"text/event-stream")).expect(1).mount(&upstream).await;
    Mock::given(method("POST")).and(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{
            "responseId":"r","candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}
        }}))).expect(1).mount(&upstream).await;
    for streaming in [false, true] {
        let fixture = Fixture::new(&upstream.uri());
        let mut body = json!({"model":"fixture-model","stream":streaming,"messages":[{"role":"user","content":"hello"}],"max_completion_tokens":100,"reasoning_effort":"high","temperature":0.3,"top_p":0.8,"tools":[{"type":"function","function":{"name":"pwd","parameters":{"type":"object"}}}],"tool_choice":"required","response_format":{"type":"json_schema","json_schema":{"name":"result","schema":{"type":"object"}}}});
        body["stop"] = json!(["END", " STOP"]);
        body["messages"].as_array_mut().unwrap().insert(
            0,
            json!({"role":"system","content":"Preserve the caller's project rules."}),
        );
        if streaming {
            body["stream_options"] = json!({"include_usage":true});
        }
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap(),
        ));
        let selection = Selection {
            system_prompt: Some("Frozen AGY prompt".into()),
            ..Default::default()
        };
        let profile = fixture
            .provider
            .resolve_request_profile(&selection.configuration())
            .unwrap();
        let request_context = RequestAttemptContext::new(
            ModelRequestId::new("req_chat").unwrap(),
            ClientApiKeyId::new("key_fixture").unwrap(),
        )
        .with_request_profile(Some(profile))
        .with_prompt_rewrite_rules(if streaming {
            gateway_core::settings::prompt_rewrite::CompiledPromptRewrite::new(
                serde_json::from_value(
                    json!([{"name":"客户端规则","matchMode":"regex", "pattern":"(?i)Preserve","replacement":"Apply"}]),
                )
                .unwrap(),
            )
            .unwrap()
            .for_provider(&ProviderKind::new("antigravity").unwrap())
        } else {
            None
        })
        .with_middleware(
            None,
            Default::default(),
            "chat_completions".to_owned(),
            if streaming {
                ClientTransport::HttpSse
            } else {
                ClientTransport::HttpJson
            },
        );
        let mut stream = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, request(false).candidate().clone()),
                crate::support::context_with_request(request_context, CancellationToken::new()),
            )
            .await
            .unwrap();
        let mut accumulator = gateway_protocol::chat_completions::ChatAccumulator::default();
        let mut result = None;
        let mut terminal_count = 0;
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            let terminal = event
                .canonical_facts()
                .iter()
                .any(|fact| matches!(fact, gateway_core::event::GatewayEvent::Completed(_)));
            for event in stream.translate_native_response(event, terminal).unwrap() {
                assert!(!event.prefers_websocket_reconnect());
                assert!(event.session_update().is_none());
                terminal_count += usize::from(
                    event
                        .canonical_facts()
                        .iter()
                        .any(|fact| matches!(fact, GatewayEvent::Completed(_))),
                );
                if let Some(wire) = event.wire_event() {
                    assert_eq!(wire.protocol(), "chat_completions");
                    if streaming {
                        accumulator.push(wire.data()).unwrap();
                    } else {
                        result = Some(
                            serde_json::from_slice::<serde_json::Value>(
                                wire.raw_json_body().unwrap(),
                            )
                            .unwrap(),
                        );
                    }
                }
            }
        }
        assert_eq!(terminal_count, 1);
        let result = result.unwrap_or_else(|| accumulator.finish().unwrap());
        assert_eq!(result["choices"][0]["message"]["content"], "ok");
        assert_eq!(result["choices"][0]["finish_reason"], "stop");
        assert_eq!(result["usage"]["prompt_tokens"], 7);
        assert_eq!(result["usage"]["completion_tokens"], 2);
        let sent = upstream.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&sent.last().unwrap().body).unwrap();
        assert!(body["request"].get("input").is_none());
        assert_eq!(
            body["request"]["systemInstruction"]["parts"][0]["text"],
            "Frozen AGY prompt"
        );
        assert_eq!(
            body["request"]["contents"][0]["parts"][1]["text"],
            if streaming {
                "Apply the caller's project rules."
            } else {
                "Preserve the caller's project rules."
            }
        );
        assert_eq!(body["request"]["generationConfig"]["maxOutputTokens"], 100);
        assert_eq!(
            body["request"]["generationConfig"]["stopSequences"],
            json!(["END", " STOP"])
        );
        assert_eq!(
            body["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            24576
        );
        assert_eq!(
            body["request"]["toolConfig"]["functionCallingConfig"]["mode"],
            "ANY"
        );
        assert_eq!(
            body["request"]["generationConfig"]["responseJsonSchema"],
            json!({"type":"object"})
        );
        drop(stream);
        released(&fixture).await;
    }
    upstream.verify().await;
}

#[tokio::test]
async fn chat_preserves_functions_without_inventing_generation_limits() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    let upstream = MockServer::start().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .and(body_partial_json(json!({"request":{"tools":[{"functionDeclarations":[{"name":"pwd"}]}]}})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}}\n\n",
            "text/event-stream",
        ))
        .expect(2).mount(&upstream).await;
    let function =
        json!({"type":"function","function":{"name":"pwd","parameters":{"type":"object"}}});
    for explicit_null_limit in [false, true] {
        let fixture = Fixture::new(&upstream.uri());
        let mut body = json!({"model":"fixture-model","stream":true,"messages":[{"role":"user","content":"hello"}],"tools":[function]});
        if explicit_null_limit {
            body["max_completion_tokens"] = json!(null);
        }
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap(),
        ));
        let stream = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, request(false).candidate().clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        stream.try_collect::<Vec<_>>().await.unwrap();
        released(&fixture).await;
    }
    for request in upstream.received_requests().await.unwrap() {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert!(
            body["request"]["generationConfig"]
                .get("maxOutputTokens")
                .is_none()
        );
        assert!(
            body["request"]["generationConfig"]
                .get("thinkingConfig")
                .is_none()
        );
    }
}

#[tokio::test]
async fn unsupported_chat_search_options_fail_before_sending_and_release_the_lease() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{PublicModelId, RoutingContext},
    };
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let snapshot = search_snapshot(&fixture).await;
    for options in [
        json!({"user_location":{"type":"approximate","approximate":{"country":"US"}}}),
        json!({"search_context_size":"high"}),
    ] {
        let body = json!({"model":"fixture-model","messages":[{"role":"user","content":"hello"}],"web_search_options":options});
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap(),
        ));
        let plan = snapshot
            .plan(
                &PublicModelId::new("fixture-model").unwrap(),
                &operation,
                fixture.store.account_scope(),
                &RoutingContext::default(),
            )
            .unwrap();
        let error = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(operation, plan.candidates()[0].clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .err()
            .expect("unsupported search options cannot silently disappear");
        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(error.error_details().is_some());
        let public = gateway_core::error::GatewayError::from_provider(&error);
        assert_eq!(public.client_error_code(), Some("unsupported_parameter"));
        let field = options.as_object().unwrap().keys().next().unwrap();
        assert_eq!(
            public.client_error_parameter(),
            Some(format!("web_search_options.{field}").as_str())
        );
        released(&fixture).await;
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

async fn search_snapshot(fixture: &Fixture) -> gateway_core::routing::RuntimeSnapshot {
    use gateway_core::{
        routing::{ConfigRevision, ProviderModel, RuntimeSnapshot},
        settings::SettingsValues,
    };
    {
        let mut catalog = fixture.store.primary().catalog.lock().unwrap();
        let (_, bytes) = catalog.as_mut().unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        for level in ["low", "high"] {
            value["models"][format!("family-{level}")] = json!({"displayName": level});
        }
        value["groupedModels"] = json!({"family":{"supportedThinkingLevels":[{"thinkingSuffix":"low"},{"thinkingSuffix":"high"}]}});
        value["webSearchModelIds"] = json!(["search-only", "not-selected"]);
        *bytes = value.to_string().into();
    }
    let kind = ProviderKind::new("antigravity").unwrap();
    let models = fixture.provider.query_model_capabilities().await.unwrap();
    assert!(
        !models
            .iter()
            .any(|m| m.upstream_model().as_str() == "search-only")
    );
    RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![kind.clone()],
        models
            .iter()
            .map(|m| {
                ProviderModel::new(
                    kind.clone(),
                    m.upstream_model().clone(),
                    m.capabilities().clone(),
                )
            })
            .collect(),
        vec![],
    )
    .unwrap()
}

#[tokio::test]
async fn native_search_routes_the_client_helper_and_groups_and_preserves_grounding() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{PublicModelId, RoutingContext},
        validation::RoutingError,
    };
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let snapshot = search_snapshot(&fixture).await;
    let body = json!({
        "contents":[{"role":"user","parts":[{"text":"Find the source"}]}],
        "tools":[{"googleSearch":{"enhancedContent":{"imageSearch":{"maxResultCount":5}}}}],
        "generationConfig":{"candidateCount":1}
    });
    let operation = |body: &serde_json::Value, stream| {
        Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(json!({"stream":stream}).as_object().unwrap().clone()),
            )
            .requiring_native_protocol(),
        )
    };
    let plan = |model: &str, op: &Operation| {
        snapshot.plan(
            &PublicModelId::new(model).unwrap(),
            op,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        )
    };
    let grounded = json!({"candidates":[{"content":{"parts":[{"text":"Found"}]},"finishReason":"STOP",
        "groundingMetadata":{"groundingChunks":[{"web":{"uri":"https://example.org/source"}}]}}]});
    let cli_body = json!({
        "contents": body["contents"],
        "systemInstruction":{"parts":[{"text":"Search the web"}]},
        "generationConfig":{}, "tools":[{"googleSearch":{}}]
    });
    for (requested, target, kind, body) in [
        (
            "gemini-3.1-flash-lite-preview",
            "search-only",
            "web_search",
            &cli_body,
        ),
        ("family", "search-only", "web_search", &body),
        ("family-low", "family-low", "agent", &body),
    ] {
        let op = operation(body, false);
        let route = plan(requested, &op).unwrap();
        let [candidate] = route.candidates() else {
            panic!("one eligible target")
        };
        let expected_request = if body.get("systemInstruction").is_some() {
            json!({"tools":body["tools"],"generationConfig":body["generationConfig"]})
        } else {
            json!({"contents":body["contents"],"tools":body["tools"],"generationConfig":body["generationConfig"]})
        };
        let _upstream = Mock::given(path("/v1internal:generateContent"))
            .and(body_partial_json(
                json!({"model":target,"requestType":kind,"request":expected_request}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":grounded})))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let events = fixture
            .provider
            .clone()
            .execute(
                ProviderRequest::new(op, candidate.clone()),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let wire = events
            .iter()
            .find_map(|event| event.wire_event()?.raw_json_body())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(wire).unwrap(),
            grounded
        );
        released(&fixture).await;
    }
    let mut mixed = body.clone();
    mixed["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"functionDeclarations":[{"name":"lookup"}]}));
    let mut explicit = body.clone();
    explicit["generationConfig"]["thinkingConfig"] = json!({"thinkingLevel":"UNSUPPORTED"});
    for op in [
        operation(&body, true),
        operation(&json!({"contents":body["contents"]}), false),
        operation(&mixed, false),
        operation(&explicit, false),
    ] {
        assert!(matches!(
            plan("gemini-3.1-flash-lite-preview", &op),
            Err(RoutingError::ModelNotFound { .. })
        ));
        assert!(matches!(
            plan("family", &op),
            Err(RoutingError::InvalidReasoningVariant)
        ));
    }
    let helper = PublicModelId::new("gemini-3.1-flash-lite-preview").unwrap();
    let op = operation(&body, false);
    for target in ["family-low", "missing-mapped-model"] {
        let settings = snapshot
            .settings()
            .clone()
            .with_model_mappings([(helper.as_str().to_owned(), target.to_owned())].into());
        let result = snapshot.with_settings(&settings).unwrap().plan(
            &helper,
            &op,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        );
        if target == "family-low" {
            let route = result.unwrap();
            assert_eq!(
                route.candidates()[0].upstream_model().unwrap().as_str(),
                target
            );
            assert!(!route.candidates()[0].uses_dedicated_web_search());
        } else {
            assert!(matches!(result, Err(RoutingError::ModelNotFound { .. })));
        }
    }
    server.verify().await;
}

#[tokio::test]
async fn chat_search_uses_catalog_target_and_delivers_grounded_terminal() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        event::GatewayEvent,
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{PublicModelId, RoutingContext},
    };
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let snapshot = search_snapshot(&fixture).await;
    let body = json!({"model":"fixture-model","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"你好"}],"web_search_options":{}});
    let op = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
            .unwrap(),
    ));
    let plan = snapshot
        .plan(
            &PublicModelId::new("fixture-model").unwrap(),
            &op,
            fixture.store.account_scope(),
            &RoutingContext::default(),
        )
        .unwrap();
    let candidate = &plan.candidates()[0];
    assert_eq!(candidate.upstream_model().unwrap().as_str(), "search-only");
    Mock::given(path("/v1internal:generateContent")).and(body_partial_json(json!({
        "model":"search-only","requestType":"web_search","request":{"tools":[{"googleSearch":{}}],"contents":[{"role":"user","parts":[{"text":"你好"}]}]}
    }))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{
        "responseId":"r","candidates":[{"content":{"parts":[{"text":"前 "},{"text":"答案"}]},"finishReason":"STOP",
        "groundingMetadata":{"webSearchQueries":["你好"],"groundingChunks":[{"web":{"uri":"https://example.org","title":"来源"}}],
        "groundingSupports":[{"segment":{"partIndex":1,"endIndex":6},"groundingChunkIndices":[0]}]}}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}}))).expect(1).mount(&server).await;
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            ProviderRequest::new(op, candidate.clone()),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut wire = Vec::new();
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        let terminal = event
            .canonical_facts()
            .iter()
            .any(|f| matches!(f, GatewayEvent::Completed(_)));
        for translated in stream.translate_native_response(event, terminal).unwrap() {
            if let Some(frame) = translated.wire_event() {
                assert_eq!(frame.protocol(), "chat_completions");
                wire.push(frame.data().clone());
            }
        }
    }
    let mut accumulator = gateway_protocol::chat_completions::ChatAccumulator::default();
    for chunk in &wire {
        accumulator.push(chunk).unwrap();
    }
    let response = accumulator.finish().unwrap();
    assert_eq!(response["model"], "fixture-model");
    assert_eq!(response["usage"]["total_tokens"], 7);
    let citation = &response["choices"][0]["message"]["annotations"][0]["url_citation"];
    assert_eq!(citation["start_index"], 2);
    assert_eq!(citation["end_index"], 4);
    assert_eq!(citation["url"], "https://example.org");
    server.verify().await;
    drop(stream);
    released(&fixture).await;
}

#[tokio::test]
async fn bare_generic_429_prohibits_retry_skips_cooldown_and_preserves_account_health() {
    use gateway_core::engine::provider::ProviderStream;
    const BARE_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
    let upstream = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_BODY, "application/json"))
        .expect(1)
        .mount(&upstream)
        .await;
    let fixture = Fixture::new(&upstream.uri());
    let stream: ProviderStream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.upstream_status(), Some(429));
    assert!(error.retry_is_prohibited());
    assert!(!error.replay_is_safe());
    assert!(!error.allows_pre_delivery_retry());
    // Must NOT write shared cooldown
    assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
    // Must NOT penalize account failure rate
    let account_id = gateway_core::account::ProviderAccountId::new("acct_fixture").unwrap();
    let (failure_bps, _) = fixture
        .feedback
        .scheduling_signals(&ProviderKind::new("antigravity").unwrap(), &account_id);
    assert_eq!(failure_bps, None);
    released(&fixture).await;
    // Subsequent normal request on the same account still succeeds immediately
    upstream.reset().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {
                "responseId": "ok-1",
                "candidates": [{"content": {"parts": [{"text": "OK"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 1}
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    let ok_stream = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let events = ok_stream.try_collect::<Vec<_>>().await.unwrap();
    assert!(!events.is_empty());
    upstream.verify().await;
    released(&fixture).await;
}

#[tokio::test]
async fn placeholder_only_stream_eof_emits_no_client_wire_skips_cooldown_and_preserves_account_health()
 {
    use gateway_core::engine::provider::ProviderRequest;
    use gateway_core::error::ProviderDiagnostic;
    use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload};

    let upstream = MockServer::start().await;
    let placeholder = json!({
        "response": {
            "responseId": "r-placeholder-eof",
            "modelVersion": "fixture-model",
            "usageMetadata": {
                "promptTokenCount": 49982,
                "totalTokenCount": 49982
            }
        }
    });
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {placeholder}\n\n"), "text/event-stream"),
        )
        .expect(2)
        .mount(&upstream)
        .await;
    let fixture = Fixture::new(&upstream.uri());

    // 1. Native GenAI streaming request
    let mut genai_stream = fixture
        .provider
        .clone()
        .execute(
            request(true),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut genai_client_events = 0usize;
    let mut genai_err = None;
    while let Some(item) = genai_stream.next().await {
        match item {
            Ok(event) => {
                if event.has_client_event() {
                    genai_client_events += 1;
                }
            }
            Err(err) => {
                genai_err = Some(err);
                break;
            }
        }
    }
    drop(genai_stream);
    assert_eq!(genai_client_events, 0);
    let genai_err = genai_err.expect("placeholder-only GenAI stream must fail before committing");
    assert_eq!(genai_err.kind(), ProviderErrorKind::Protocol);
    assert!(genai_err.retry_is_prohibited());
    assert!(!genai_err.replay_is_safe());
    assert_eq!(
        genai_err.diagnostic().and_then(ProviderDiagnostic::code),
        Some("placeholder_only_eof")
    );
    released(&fixture).await;

    // 2. Translated Chat Completions streaming request (must NOT emit early assistant role chunk)
    let chat_body = json!({
        "model": "fixture-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let chat_op = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("chat_completions", chat_body.as_object().unwrap().clone())
            .unwrap(),
    ));
    let chat_req = ProviderRequest::new(chat_op, request(true).candidate().clone());
    let mut chat_stream = fixture
        .provider
        .clone()
        .execute(
            chat_req,
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut chat_client_events = 0usize;
    let mut chat_err = None;
    while let Some(item) = chat_stream.next().await {
        match item {
            Ok(event) => {
                if event.has_client_event() {
                    chat_client_events += 1;
                }
            }
            Err(err) => {
                chat_err = Some(err);
                break;
            }
        }
    }
    drop(chat_stream);
    assert_eq!(chat_client_events, 0);
    let chat_err =
        chat_err.expect("placeholder-only Chat stream must fail before emitting assistant chunk");
    assert_eq!(chat_err.kind(), ProviderErrorKind::Protocol);
    assert!(chat_err.retry_is_prohibited());
    assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
    let account_id = gateway_core::account::ProviderAccountId::new("acct_fixture").unwrap();
    let (failure_bps, _) = fixture
        .feedback
        .scheduling_signals(&ProviderKind::new("antigravity").unwrap(), &account_id);
    assert_eq!(
        failure_bps, None,
        "placeholder_only_eof must not penalize account failure rate"
    );
    upstream.verify().await;
    released(&fixture).await;
}

#[tokio::test]
async fn bare_429_soft_avoids_aggregates_forced_upstream_sse_and_falls_back_when_all_avoided() {
    use crate::{
        provider::pacing::RuntimeTuningPolicy, support::context_with_scope,
        transport::WireCompatOptions,
    };
    use gateway_core::event::GatewayEvent;
    use wiremock::matchers::query_param;

    const BARE_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;

    let server = MockServer::start().await;
    let fixture = Fixture::with_accounts_and_tuning(
        &server.uri(),
        &["fixture", "standby"],
        RuntimeTuningPolicy {
            wire_compat: WireCompatOptions {
                force_upstream_sse: true,
                normalize_wire_format: true,
            },
            bare429_soft_avoid: Duration::from_secs(5),
            ..Default::default()
        },
    );
    let make_ctx = || {
        context_with_scope(
            RequestAttemptContext::new(
                ModelRequestId::new("req_soft_avoid").unwrap(),
                ClientApiKeyId::new("key_fixture").unwrap(),
            )
            .with_request_profile(Some(frozen_profile())),
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
            CancellationToken::new(),
            fixture.store.account_scope(),
        )
    };
    let sse_success = concat!(
        "data: {\"response\":{\"responseId\":\"agg-resp-1\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello, \"}]}}]}}\n\n",
        "data: {\"response\":{\"responseId\":\"agg-resp-1\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"world!\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":4,\"totalTokenCount\":16}}}\n\n"
    );

    // 第 1 次非流式请求命中 acct_fixture 并收到精确裸 429，不写共享冷却
    {
        let _mock = Mock::given(method("POST"))
            .and(path("/v1internal:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .and(header("authorization", "Bearer fixture-access"))
            .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_BODY, "application/json"))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let stream = fixture
            .provider
            .clone()
            .execute(request(false), make_ctx())
            .await
            .unwrap();
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_fixture"
        );
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
        assert_eq!(error.upstream_status(), Some(429));
        assert!(error.retry_is_prohibited());
        assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
        released(&fixture).await;
    }

    // 第 2 次非流式请求因软避让切到 acct_standby，上游走强制 SSE 并聚合为单条完整 GenAI JSON
    {
        let _mock = Mock::given(method("POST"))
            .and(path("/v1internal:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .and(header("authorization", "Bearer standby-access"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_success, "text/event-stream"))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let stream = fixture
            .provider
            .clone()
            .execute(request(false), make_ctx())
            .await
            .unwrap();
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_standby"
        );
        let events = stream.try_collect::<Vec<_>>().await.unwrap();
        let wire_bodies: Vec<_> = events
            .iter()
            .filter_map(|event| event.wire_event()?.raw_json_body())
            .collect();
        assert_eq!(wire_bodies.len(), 1);
        let payload: serde_json::Value = serde_json::from_slice(wire_bodies[0]).unwrap();
        assert_eq!(payload["responseId"], "agg-resp-1");
        assert_eq!(
            payload["candidates"][0]["content"]["parts"][0]["text"],
            "Hello, world!"
        );
        assert_eq!(payload["candidates"][0]["finishReason"], "STOP");
        assert_eq!(payload["usageMetadata"]["promptTokenCount"], 12);
        assert_eq!(payload["usageMetadata"]["candidatesTokenCount"], 4);
        assert_eq!(payload["usageMetadata"]["totalTokenCount"], 16);
        assert!(
            events
                .iter()
                .flat_map(|event| event.canonical_facts())
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
        );
        released(&fixture).await;
    }

    // 第 3 次请求让 acct_standby 也触发一次精确裸 429，使两号同时落在 5s 软避让窗内
    {
        let _mock = Mock::given(method("POST"))
            .and(path("/v1internal:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .and(header("authorization", "Bearer standby-access"))
            .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_BODY, "application/json"))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let stream = fixture
            .provider
            .clone()
            .execute(request(false), make_ctx())
            .await
            .unwrap();
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_standby"
        );
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
        assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
        released(&fixture).await;
    }

    // 第 4 次请求全池均在软避让窗内，必须自动回退选号并发出上游请求而非返回 NoEligibleAccount
    {
        let _mock = Mock::given(method("POST"))
            .and(path("/v1internal:streamGenerateContent"))
            .and(query_param("alt", "sse"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_success, "text/event-stream"))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let stream = fixture
            .provider
            .clone()
            .execute(request(false), make_ctx())
            .await
            .unwrap();
        let events = stream.try_collect::<Vec<_>>().await.unwrap();
        assert!(
            events
                .iter()
                .flat_map(|event| event.canonical_facts())
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
        );
        assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
        released(&fixture).await;
    }
    let recorded = server.received_requests().await.unwrap();
    let first_env: serde_json::Value = serde_json::from_slice(&recorded[0].body).unwrap();
    let second_env: serde_json::Value = serde_json::from_slice(&recorded[1].body).unwrap();
    let first_sid = first_env["request"]["sessionId"].as_str().unwrap();
    let second_sid = second_env["request"]["sessionId"].as_str().unwrap();
    assert!(!first_sid.is_empty() && !second_sid.is_empty());
    assert_ne!(
        first_sid, second_sid,
        "fallback sessionId must be isolated per Google account"
    );
    server.verify().await;
}

#[tokio::test]
async fn bare_429_sample_capture_deduplicates_caps_and_redacts_credentials() {
    use crate::provider::pacing::RuntimeTuningPolicy;
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{GenerateRequest, Operation, ProtocolPayload},
    };
    use gateway_protocol::genai::GENAI_PROTOCOL;

    const BARE_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_BODY, "application/json"))
        .expect(5)
        .mount(&server)
        .await;
    let dir_redacted = tempfile::tempdir().unwrap();
    let fixture_redacted = Fixture::with_accounts_and_tuning(
        &server.uri(),
        &["fixture"],
        RuntimeTuningPolicy {
            sample_capture_dir: Some(dir_redacted.path().to_path_buf()),
            sample_capture_max: 1,
            sample_capture_include_body: false,
            ..Default::default()
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::with_accounts_and_tuning(
        &server.uri(),
        &["fixture"],
        RuntimeTuningPolicy {
            sample_capture_dir: Some(dir.path().to_path_buf()),
            sample_capture_max: 2,
            sample_capture_include_body: true,
            ..Default::default()
        },
    );
    let candidate = request(false).candidate().clone();
    let request_with_text = |text: &str| {
        let op = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                GENAI_PROTOCOL,
                json!({"contents":[{"parts":[{"text":text}]}]})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap()
            .with_context(json!({"stream":false}).as_object().unwrap().clone()),
        ));
        ProviderRequest::new(op, candidate.clone())
    };

    // 默认 include_body=false 时只落盘脱敏结构摘要，不含任何请求原文
    let default_stream = fixture_redacted
        .provider
        .clone()
        .execute(
            request_with_text("secret-user-prompt-alpha token=fixture-access"),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(
        default_stream
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err()
            .kind(),
        ProviderErrorKind::RateLimited
    );
    released(&fixture_redacted).await;
    let mut redacted_files = Vec::new();
    for _ in 0..50 {
        redacted_files = std::fs::read_dir(dir_redacted.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        if redacted_files.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(redacted_files.len(), 1);
    let redacted_raw = std::fs::read_to_string(&redacted_files[0]).unwrap();
    assert!(!redacted_raw.contains("secret-user-prompt-alpha"));
    assert!(!redacted_raw.contains("fixture-access"));
    let redacted_doc: serde_json::Value = serde_json::from_str(&redacted_raw).unwrap();
    assert!(redacted_doc.get("inbound_body").is_none());
    assert!(redacted_doc["structural_summary"].is_object());

    // 发送 2 次相同正文和 2 次不同正文，共 4 次裸 429 与 3 种不同内容指纹
    for text in [
        "sample-body-one token=fixture-access",
        "sample-body-one token=fixture-access",
        "sample-body-two",
        "sample-body-three",
    ] {
        let stream = fixture
            .provider
            .clone()
            .execute(
                request_with_text(text),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
        released(&fixture).await;
    }

    let list_json_files = || {
        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        files.sort();
        files
    };
    let mut files = Vec::new();
    for _ in 0..50 {
        files = list_json_files();
        if files.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(files.len(), 2);
    // 额外短暂等待确认封顶后不再落盘第 3 个样本
    tokio::time::sleep(Duration::from_millis(80)).await;
    let files = list_json_files();
    assert_eq!(files.len(), 2);

    let mut hmacs = std::collections::BTreeSet::new();
    for path in &files {
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(!raw.contains("fixture-access"));
        assert!(!raw.contains("fixture-refresh"));
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["model"], "fixture-model");
        assert_eq!(doc["account_id"], "acct_fixture");
        let hmac = doc["content_hmac"].as_str().unwrap();
        assert!(!hmac.is_empty());
        hmacs.insert(hmac.to_owned());
        assert!(
            doc["tenant_hash"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(doc["inbound_body"].is_object());
        assert!(doc["structural_summary"].is_object());
    }
    assert_eq!(hmacs.len(), 2);
    server.verify().await;
}

#[tokio::test]
async fn cancelling_during_account_pacing_wait_returns_not_sent_without_hitting_upstream() {
    use crate::provider::pacing::RuntimeTuningPolicy;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": {
                "responseId": "paced-1",
                "candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}]
            }
        })))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = Fixture::with_accounts_and_tuning(
        &server.uri(),
        &["fixture"],
        RuntimeTuningPolicy {
            account_pacing: Duration::from_millis(220),
            ..Default::default()
        },
    );

    // 第 1 次请求立即发送并占用该账号未来 220ms 的出站节拍槽
    let first = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let events = first.try_collect::<Vec<_>>().await.unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    released(&fixture).await;

    // 第 2 次请求进入节拍等待后取消，必须返回 Cancelled、标记为未发送并回滚其预占槽位
    let cancel = CancellationToken::new();
    let mut second = fixture
        .provider
        .clone()
        .execute(request(false), context(frozen_profile(), cancel.clone()))
        .await
        .unwrap();
    let next = second.next();
    tokio::pin!(next);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut next)
            .await
            .is_err()
    );
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(1), next)
        .await
        .expect("cancelling pacing wait completes immediately")
        .unwrap()
        .expect_err("cancelled pacing wait returns error");
    assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    drop(second);
    released(&fixture).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    // 等待第 1 次请求原本的 220ms 窗口走完后，第 3 次请求应立即完成而不会被取消者推迟到 440ms
    tokio::time::sleep(Duration::from_millis(200)).await;
    let third_started = std::time::Instant::now();
    let third = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let third_events = third.try_collect::<Vec<_>>().await.unwrap();
    assert!(third_events.iter().any(|event| event.has_client_event()));
    assert!(third_started.elapsed() < Duration::from_millis(120));
    released(&fixture).await;
    server.verify().await;
}

#[tokio::test]
async fn chat_protocol_account_switch_isolates_session_id_and_tags_v2_rewrite_version() {
    use super::affinity::session_request;
    use crate::{
        provider::pacing::RuntimeTuningPolicy, support::context_with_scope,
        transport::WireCompatOptions,
    };
    use gateway_core::{
        account::{AccountAffinity, AccountSelectionPolicy, RotationStrategy},
        engine::{ModelRequestId, RequestAttemptContext},
        lifecycle::CancellationToken,
        policy::ClientApiKeyId,
    };
    use gateway_protocol::chat_completions::CHAT_PROTOCOL;
    use std::num::NonZeroU32;
    use wiremock::matchers::query_param;

    const BARE_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
    let sse_ok = "data: {\"response\":{\"responseId\":\"chat-r1\",\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hello chat\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":6,\"candidatesTokenCount\":2,\"totalTokenCount\":8}}}\n\n";

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1internal:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("authorization", "Bearer fixture-access"))
        .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_BODY, "application/json"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1internal:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("authorization", "Bearer standby-access"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_ok, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::with_accounts_and_tuning(
        &server.uri(),
        &["fixture", "standby"],
        RuntimeTuningPolicy {
            wire_compat: WireCompatOptions {
                force_upstream_sse: true,
                normalize_wire_format: true,
            },
            bare429_soft_avoid: Duration::from_secs(5),
            sample_capture_dir: Some(dir.path().to_path_buf()),
            sample_capture_max: 1,
            sample_capture_include_body: false,
            ..Default::default()
        },
    );

    let make_chat_req = || {
        session_request(
            CHAT_PROTOCOL,
            json!({
                "model": "fixture-model",
                "messages": [{"role": "user", "content": "ping"}],
                "stream": false
            }),
            json!({"headers": {"x-http-session-id": "chat-session-shared"}}),
        )
    };
    let make_ctx = |req_id: &str| {
        context_with_scope(
            RequestAttemptContext::new(
                ModelRequestId::new(req_id).unwrap(),
                ClientApiKeyId::new("key_fixture").unwrap(),
            ),
            AccountSelectionPolicy::new(RotationStrategy::RoundRobin, NonZeroU32::new(4).unwrap())
                .with_account_affinity(AccountAffinity::Preferred),
            CancellationToken::new(),
            fixture.store.account_scope(),
        )
    };

    // 第 1 次绑定 acct_fixture 并触发裸 429
    let first = fixture
        .provider
        .clone()
        .execute(make_chat_req(), make_ctx("req_chat_1"))
        .await
        .unwrap();
    assert_eq!(
        first.metadata().provider_account_id().as_str(),
        "acct_fixture"
    );
    assert_eq!(
        first.try_collect::<Vec<_>>().await.unwrap_err().kind(),
        ProviderErrorKind::RateLimited
    );
    released(&fixture).await;

    // 第 2 次在 Preferred 软避让下切至 acct_standby（account_switch = true）并经强制 SSE 聚合 + Translator 投影返回完整 Chat JSON
    let mut second = fixture
        .provider
        .clone()
        .execute(make_chat_req(), make_ctx("req_chat_2"))
        .await
        .unwrap();
    assert_eq!(
        second.metadata().provider_account_id().as_str(),
        "acct_standby"
    );
    let mut chat_frames = Vec::new();
    while let Some(event) = second.next().await {
        let event = event.unwrap();
        let terminal = event
            .canonical_facts()
            .iter()
            .any(|fact| matches!(fact, gateway_core::event::GatewayEvent::Completed(_)));
        for translated in second.translate_native_response(event, terminal).unwrap() {
            if let Some(frame) = translated.wire_event() {
                assert_eq!(frame.protocol(), CHAT_PROTOCOL);
                chat_frames.push(frame.raw_json_body().unwrap().to_vec());
            }
        }
    }
    assert_eq!(chat_frames.len(), 1);
    let chat_json: serde_json::Value = serde_json::from_slice(&chat_frames[0]).unwrap();
    assert_eq!(chat_json["choices"][0]["message"]["content"], "hello chat");
    assert_eq!(chat_json["usage"]["total_tokens"], 8);
    drop(second);
    released(&fixture).await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let env_a: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let env_b: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    let sid_a = env_a["request"]["sessionId"].as_str().unwrap();
    let sid_b = env_b["request"]["sessionId"].as_str().unwrap();
    assert!(!sid_a.is_empty() && !sid_b.is_empty());
    assert_ne!(
        sid_a, sid_b,
        "Chat path must isolate sessionId across accounts on account_switch"
    );

    let mut sample_files = Vec::new();
    for _ in 0..50 {
        sample_files = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        if sample_files.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sample_files.len(), 1);
    let sample_doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sample_files[0]).unwrap()).unwrap();
    assert_eq!(
        sample_doc["structural_summary"]["rewrite_version"],
        "agy-sysuser-v2-sse-compat"
    );
    server.verify().await;
}

#[tokio::test]
async fn fifo_account_pacer_spaces_ten_concurrent_requests_and_never_leaks_uncommitted_slot() {
    use crate::provider::pacing::AccountPacer;
    use gateway_core::{account::ProviderAccountId, lifecycle::Deadline};
    use std::sync::{Arc, Mutex};

    let pacer = Arc::new(AccountPacer::default());
    let acct = ProviderAccountId::new("acct_pacer").unwrap();

    // 模拟 wait_turn 已经返回 reservation，但进入实际 HTTP 发送前因取消/超时丢弃（未调用 commit）：
    // 下一笔 5s 周期请求必须 0 延迟立即获准，绝不泄漏未来槽位
    let uncommitted = pacer
        .wait_turn(
            &acct,
            Duration::from_secs(5),
            &CancellationToken::new(),
            Deadline::default(),
        )
        .await
        .unwrap();
    drop(uncommitted);

    let immediate_started = std::time::Instant::now();
    let mut committed_probe = pacer
        .wait_turn(
            &acct,
            Duration::from_millis(30),
            &CancellationToken::new(),
            Deadline::default(),
        )
        .await
        .unwrap();
    assert!(immediate_started.elapsed() < Duration::from_millis(50));
    committed_probe.commit();
    drop(committed_probe);
    tokio::time::sleep(Duration::from_millis(35)).await;

    // 10 个并发请求（超过旧实现 8 槽阈值）竞争同一账号门控，验证严格串行间隔且无同刻突发压缩
    let stamps: Arc<Mutex<Vec<std::time::Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let pacing = Duration::from_millis(25);
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let pacer = pacer.clone();
        let acct = acct.clone();
        let stamps = stamps.clone();
        tasks.push(tokio::spawn(async move {
            let mut res = pacer
                .wait_turn(
                    &acct,
                    pacing,
                    &CancellationToken::new(),
                    Deadline::default(),
                )
                .await
                .unwrap();
            stamps.lock().unwrap().push(std::time::Instant::now());
            res.commit();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let recorded = stamps.lock().unwrap().clone();
    assert_eq!(recorded.len(), 10);
    for pair in recorded.windows(2) {
        assert!(
            pair[1].saturating_duration_since(pair[0]) >= Duration::from_millis(18),
            "adjacent commits must not collapse into a simultaneous burst: {:?}",
            pair[1].saturating_duration_since(pair[0])
        );
    }
    assert!(
        recorded[9].saturating_duration_since(recorded[0]) >= Duration::from_millis(200),
        "10 paced requests must span 9 intervals"
    );
}

pub(super) const HEALTH_H1: &str = r#"{"error":{"code":403,"message":"This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION","domain":"cloudcode-pa.googleapis.com","metadata":{"uiMessage":"true","appeal_url":"https://forms.gle/EXAMPLE","appeal_url_link_text":"Submit Appeal"}}]}}"#;
pub(super) const HEALTH_H2: &str = r#"{"error":{"code":403,"message":"Verify your account to continue.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED","domain":"cloudcode-pa.googleapis.com","metadata":{"validation_learn_more_link_text":"Learn more","validation_learn_more_url":"https://support.google.com/accounts/answer/EXAMPLE","validation_error_message":"Verify your account to continue.","validation_url_link_text":"Verify your account","validation_url":"https://accounts.google.com/v3/signin/continue?EXAMPLE"}},{"@type":"type.googleapis.com/google.rpc.Help","links":[{"description":"Verify your account","url":"https://accounts.google.com/v3/signin/continue?EXAMPLE"}]}]}}"#;
pub(super) const HEALTH_H3: &str =
    r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#;

#[tokio::test]
async fn oauth_generation_health_errors_are_persisted_and_retryable() {
    use crate::{provider::pacing::RuntimeTuningPolicy, transport::WireCompatOptions};
    use gateway_core::{
        account::{AccountErrorReason as Reason, AccountStatus},
        error::{GatewayError, GatewayErrorKind, PreDeliveryRetry},
    };

    for (status, body, reason, state, message) in [
        (
            403,
            HEALTH_H1,
            Reason::AccountBanned,
            CredentialState::Banned,
            "Google 403 TOS_VIOLATION: This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product. Appeal: https://forms.gle/EXAMPLE",
        ),
        (
            403,
            HEALTH_H2,
            Reason::AccountUnverified,
            CredentialState::Invalid,
            "Google 403 VALIDATION_REQUIRED: Verify your account to continue. Verify: https://accounts.google.com/v3/signin/continue?EXAMPLE",
        ),
        (
            404,
            HEALTH_H3,
            Reason::UpstreamNotFound,
            CredentialState::Invalid,
            "Google 404 NOT_FOUND (fixture-model): Requested entity was not found.",
        ),
    ] {
        let upstream = MockServer::start().await;
        let forced_sse = status == 404;
        let client_streaming = reason == Reason::AccountBanned;
        let attempts = if forced_sse { 2 } else { 1 };
        let route = if forced_sse || client_streaming {
            "/v1internal:streamGenerateContent"
        } else {
            "/v1internal:generateContent"
        };
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .expect(attempts)
            .mount(&upstream)
            .await;
        let fixture = Fixture::with_accounts_and_tuning(
            &upstream.uri(),
            &["fixture"],
            RuntimeTuningPolicy {
                wire_compat: WireCompatOptions {
                    force_upstream_sse: forced_sse,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        for attempt in 1..=attempts {
            let error = fixture
                .provider
                .clone()
                .execute(
                    request(client_streaming),
                    context(frozen_profile(), CancellationToken::new()),
                )
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ProviderErrorKind::PermissionDenied);
            assert_eq!(error.upstream_status(), Some(status));
            assert!(error.replay_is_safe());
            assert!(!error.retries_same_account());
            assert!(matches!(
                error.pre_delivery_retry(),
                Some(PreDeliveryRetry::AccountRotation)
            ));
            let mapped = GatewayError::from_provider(&error);
            assert_eq!(mapped.kind(), GatewayErrorKind::UpstreamUnavailable);
            assert_eq!(
                mapped.safe_message(),
                "The upstream account does not have permission for this request."
            );
            if attempt < attempts {
                assert_eq!(fixture.store.primary().account().last_error_reason(), None);
            }
        }
        let account = fixture.store.primary().wait_for_health(Some(reason)).await;
        assert_eq!(account.credential_state(), state);
        assert_eq!(account.last_error_reason(), Some(reason));
        assert_eq!(account.last_error_message(), Some(message));
        assert_eq!(
            account.status_projection(SystemTime::now(), None).status,
            AccountStatus::Error
        );
        assert!(account.enabled());
        assert_eq!(Reason::parse(reason.as_str()), Some(reason));
        assert!(
            matches!(fixture.provider.clone().execute(request(false), context(frozen_profile(), CancellationToken::new())).await,
            Err(error) if error.kind() == ProviderErrorKind::NoEligibleAccount)
        );
        upstream.verify().await;
    }
}

#[tokio::test]
async fn health_recheck_recovers_and_handles_class_changes_without_lowering_rank() {
    use gateway_core::account::AccountErrorReason as Reason;

    for (old_reason, response, expected) in [
        (
            Reason::UpstreamNotFound,
            (
                200,
                r#"{"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#,
            ),
            None,
        ),
        (
            Reason::UpstreamNotFound,
            (403, HEALTH_H2),
            Some(Reason::AccountUnverified),
        ),
        (
            Reason::AccountBanned,
            (403, HEALTH_H2),
            Some(Reason::AccountBanned),
        ),
    ] {
        let upstream = MockServer::start().await;
        mock_project(&upstream).await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(
                ResponseTemplate::new(response.0).set_body_raw(response.1, "application/json"),
            )
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let id = {
            let mut current = fixture.store.primary().loaded.lock().unwrap();
            current.account = current.account.clone().with_account_facts(
                true,
                old_reason.antigravity_health_state().unwrap(),
                current.account.quota(),
                Some(old_reason),
                None,
            );
            current.account.id().clone()
        };
        let result = fixture
            .provider
            .clone()
            .execute(
                request(false),
                diagnostic_context(AccountProbeTarget::AntigravityHealthRecheck(id)),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await;
        assert_eq!(result.is_ok(), response.0 == 200);
        let account = fixture.store.primary().wait_for_health(expected).await;
        assert_eq!(account.last_error_reason(), expected);
        assert_eq!(
            account.credential_state(),
            expected
                .and_then(Reason::antigravity_health_state)
                .unwrap_or(CredentialState::Ready)
        );
        upstream.verify().await;
    }
}

#[tokio::test]
async fn health_feedback_is_disabled_for_freeze_recovery_and_disabled_accounts() {
    use gateway_core::account::AccountErrorReason as Reason;

    for enabled in [true, false] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri());
        let id = {
            let mut current = fixture.store.primary().loaded.lock().unwrap();
            current.account = current.account.clone().with_account_facts(
                enabled,
                CredentialState::Invalid,
                current.account.quota(),
                Some(Reason::UpstreamNotFound),
                None,
            );
            current.account.id().clone()
        };
        if !enabled {
            let probe = AccountProbeTarget::AntigravityHealthRecheck(id.clone());
            let result = fixture
                .provider
                .clone()
                .execute(request(false), diagnostic_context(probe))
                .await;
            assert!(
                matches!(result, Err(error) if error.kind() == ProviderErrorKind::NoEligibleAccount)
            );
            assert!(server.received_requests().await.unwrap().is_empty());
        }
        mock_project(&server).await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(403).set_body_raw(HEALTH_H1, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let target = if enabled {
            AccountProbeTarget::FreezeRecovery(id)
        } else {
            AccountProbeTarget::ConnectionTest(id)
        };
        let error = fixture
            .provider
            .clone()
            .execute(request(false), diagnostic_context(target))
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(error.replay_is_safe());
        let account = fixture.store.primary().account();
        assert_eq!(account.last_error_reason(), Some(Reason::UpstreamNotFound));
    }
}

#[tokio::test]
async fn generation_health_classification_ignores_other_errors_and_drops_unsafe_links() {
    use gateway_core::account::AccountErrorReason as Reason;

    let unsafe_h2 = HEALTH_H2.replace("accounts.google.com", "accounts.google.com.example.test");
    let plain_403 = HEALTH_H1
        .replace("violation of Terms of Service", "maintenance")
        .replace("TOS_VIOLATION", "OTHER_REASON");
    let missing_status = HEALTH_H3.replace("NOT_FOUND", "OTHER_STATUS");
    for (status, body, kind, reason) in [
        (
            403,
            plain_403.as_str(),
            ProviderErrorKind::PermissionDenied,
            None,
        ),
        (
            404,
            missing_status.as_str(),
            ProviderErrorKind::InvalidRequest,
            None,
        ),
        (
            403,
            unsafe_h2.as_str(),
            ProviderErrorKind::PermissionDenied,
            Some(Reason::AccountUnverified),
        ),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        let error = fixture
            .provider
            .clone()
            .execute(
                request(false),
                context(frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.replay_is_safe(), reason.is_some());
        let account = if reason.is_some() {
            fixture.store.primary().wait_for_health(reason).await
        } else {
            fixture.store.primary().account()
        };
        assert_eq!(account.last_error_reason(), reason);
        if reason.is_some() {
            assert_eq!(
                account.last_error_message(),
                Some("Google 403 VALIDATION_REQUIRED: Verify your account to continue.")
            );
        }
    }
}

#[tokio::test]
async fn count_tokens_and_api_key_404_do_not_change_health() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{Operation, RawJsonPayload, TokenCountRequest},
    };
    for api_key in [false, true] {
        let upstream = MockServer::start().await;
        let fixture = Fixture::new(&upstream.uri());
        let req = if api_key {
            fixture
                .store
                .use_api_key(&format!("{}/relay/v1beta/", upstream.uri()));
            request(false)
        } else {
            ProviderRequest::new(
                Operation::CountTokens(TokenCountRequest::from_raw_json(
                    RawJsonPayload::new(
                        "genai",
                        bytes::Bytes::from_static(
                            br#"{"contents":[{"parts":[{"text":"hello"}]}]}"#,
                        ),
                    )
                    .unwrap(),
                )),
                request(false).candidate().clone(),
            )
        };
        Mock::given(path(if api_key {
            "/relay/v1beta/models/fixture-model:generateContent"
        } else {
            "/v1internal:countTokens"
        }))
        .respond_with(ResponseTemplate::new(404).set_body_raw(HEALTH_H3, "application/json"))
        .expect(1)
        .mount(&upstream)
        .await;
        let error = fixture
            .provider
            .clone()
            .execute(req, context(frozen_profile(), CancellationToken::new()))
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
        assert!(!error.replay_is_safe());
        assert_eq!(
            fixture
                .store
                .primary()
                .loaded
                .lock()
                .unwrap()
                .account
                .last_error_reason(),
            None
        );
        upstream.verify().await;
    }
}
