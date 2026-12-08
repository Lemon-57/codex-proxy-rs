//! Google 拒绝的协议交付、账号范围与查询反馈合同

use crate::credential::catalog::CatalogQuery;
use crate::support::{Fixture, context, request};
use futures::TryStreamExt;
use gateway_core::{
    account::{AccountErrorReason, CredentialState, ProviderAccountId, ProviderAccountStore},
    engine::provider::Provider,
    error::{PreDeliveryRetry, ProviderErrorKind as Kind},
    lifecycle::CancellationToken,
};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const ACCOUNT_ACCESS_MESSAGE: &str =
    "The upstream account does not have permission for this request.";

fn fixture_with_enabled_health_marks(origin: &str) -> (Fixture, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let enable = dir.path().join("enable-health-marks");
    std::fs::write(&enable, []).unwrap();
    (Fixture::with_health_gate(origin, enable), dir)
}

#[tokio::test]
async fn a_late_stream_denial_finishes_with_an_error_frame_and_marks_the_account_invalid() {
    let server = MockServer::start().await;
    let rejection = json!({"error":{"code":7,"status":"PERMISSION_DENIED","message":"Verify account.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}]}});
    let body = format!(
        "data: {}\n\ndata: {rejection}\n\n",
        json!({"response":{"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}})
    );
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let (fixture, _gate_dir) = fixture_with_enabled_health_marks(&server.uri());
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            request(true),
            context(
                crate::profile::Selection::default()
                    .resolve("2.34.0", None)
                    .frozen(),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
    let first = stream.try_next().await.unwrap().unwrap();
    assert!(
        first
            .wire_event()
            .unwrap()
            .data()
            .to_string()
            .contains("partial")
    );
    let mut error = stream.try_next().await.unwrap_err();
    assert!(error.retry_is_prohibited());
    assert!(!error.allows_pre_delivery_retry());
    let events = error.take_atomic_client_events();
    assert_eq!(events.len(), 1);
    let frame = &events[0].wire_event().unwrap().data()["error"];
    assert_eq!(frame["code"], 403);
    assert_eq!(frame["status"], "PERMISSION_DENIED");
    assert_eq!(frame["details"][0]["reason"], "VALIDATION_REQUIRED");
    assert!(stream.try_next().await.unwrap().is_none());
    let account = fixture
        .store
        .primary()
        .wait_for_health(Some(AccountErrorReason::AccountUnverified))
        .await;
    assert_eq!(account.credential_state(), CredentialState::Invalid);
    assert!(account.enabled());
}

#[tokio::test]
async fn count_tokens_recognizes_a_success_status_containing_an_rpc_denial() {
    use gateway_core::{
        engine::provider::ProviderRequest,
        operation::{Operation, RawJsonPayload, TokenCountRequest},
    };
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:countTokens")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"error":{"code":7,"status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}]}}))).expect(1).mount(&server).await;
    let (fixture, _gate_dir) = fixture_with_enabled_health_marks(&server.uri());
    let input = ProviderRequest::new(
        Operation::CountTokens(TokenCountRequest::from_raw_json(
            RawJsonPayload::new("genai", br#"{"contents":[]}"#.as_slice().into()).unwrap(),
        )),
        request(false).candidate().clone(),
    );
    let error = fixture
        .provider
        .clone()
        .execute(
            input,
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
    assert_eq!(error.kind(), Kind::PermissionDenied);
    assert_eq!(error.upstream_status(), Some(403));
    assert!(error.retry_is_prohibited());
    let response = error.client_visible_upstream_response().unwrap();
    assert_eq!(response.status(), 403);
    let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
    assert_eq!(body["error"]["code"], 403);
    assert_eq!(body["error"]["status"], "PERMISSION_DENIED");
    assert_eq!(body["error"]["details"][0]["reason"], "VALIDATION_REQUIRED");
    let account = fixture
        .store
        .primary()
        .wait_for_health(Some(AccountErrorReason::AccountUnverified))
        .await;
    assert_eq!(account.credential_state(), CredentialState::Invalid);
}

#[tokio::test]
async fn structured_denials_preserve_protocol_and_only_suspend_the_confirmed_account() {
    for (status, reason, state, error_reason) in [
        (
            403,
            "VALIDATION_REQUIRED",
            CredentialState::Invalid,
            Some(AccountErrorReason::AccountUnverified),
        ),
        (
            403,
            "TOS_VIOLATION",
            CredentialState::Banned,
            Some(AccountErrorReason::AccountBanned),
        ),
        (
            403,
            "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT",
            CredentialState::Banned,
            Some(AccountErrorReason::AccountBanned),
        ),
        (
            200,
            "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT",
            CredentialState::Banned,
            Some(AccountErrorReason::AccountBanned),
        ),
        (
            403,
            "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
            CredentialState::Ready,
            None,
        ),
        (403, "PROJECT_DISABLED", CredentialState::Ready, None),
        (403, "AI_POLICY_REQUIRED", CredentialState::Ready, None),
        (
            200,
            "VALIDATION_REQUIRED",
            CredentialState::Invalid,
            Some(AccountErrorReason::AccountUnverified),
        ),
    ] {
        let server = MockServer::start().await;
        let mut metadata = json!({
            "appeal_url":"https://accounts.example.test/appeal?nonce=private",
            "appeal_url_link_text":"Submit Appeal",
            "uiMessage":"Account action required."
        });
        if reason == "VALIDATION_REQUIRED" {
            metadata["validation_url"] =
                json!("https://accounts.example.test/verify?nonce=private");
        }
        let mut body = json!({"error":{"code": if status == 200 {7} else {403},"status":"PERMISSION_DENIED","message":"Verify your account to continue.","details":[
            {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"},
            {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason,"metadata":metadata}
        ]}});
        if reason == "TOS_VIOLATION" {
            body["error"]["details"][1]["domain"] = json!("cloudcode-pa.googleapis.com");
        }
        if state == CredentialState::Banned {
            body["error"]["details"].as_array_mut().unwrap().push(json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}));
        } else if reason == "AI_POLICY_REQUIRED" {
            body["error"]["details"].as_array_mut().unwrap().push(json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"PROJECT_DISABLED"}));
        }
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        // 双账号夹具使用默认开启的健康标记门控
        let fixture = Fixture::with_two_accounts(&server.uri());
        let mut error = fixture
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
        assert_eq!(error.kind(), Kind::PermissionDenied);
        assert_eq!(error.upstream_status(), Some(403));
        // HTTP 403 的生成健康分类允许切号，HTTP 200 内的 RPC 拒绝保留上游协议
        let rotates = status == 403 && matches!(reason, "VALIDATION_REQUIRED" | "TOS_VIOLATION");
        assert_eq!(error.replay_is_safe(), rotates);
        assert_eq!(
            error.pre_delivery_retry(),
            rotates.then_some(PreDeliveryRetry::AccountRotation)
        );
        if rotates {
            assert!(!error.retries_same_account());
        }
        assert_eq!(
            error.retry_is_prohibited(),
            !rotates && (error_reason.is_some() || reason == "AI_POLICY_REQUIRED")
        );
        let fields = error.upstream_failure_fields().unwrap();
        assert_eq!(fields.code.as_deref(), Some(reason));
        let response = error.client_visible_upstream_response().unwrap();
        assert_eq!(response.status(), if rotates { 502 } else { 403 });
        let response: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        if rotates {
            assert_eq!(
                response,
                json!({"error":{"code":502,"status":"UNAVAILABLE","message":ACCOUNT_ACCESS_MESSAGE}})
            );
        } else {
            assert_eq!(response["error"]["code"], 403);
            assert_eq!(response["error"]["status"], "PERMISSION_DENIED");
            assert_eq!(response["error"]["details"][0]["reason"], reason);
            assert_eq!(
                response["error"]["message"],
                "Verify your account to continue."
            );
            assert!(response["error"]["details"][0].get("metadata").is_none());
        }
        assert!(!response.to_string().contains("nonce=private"));
        let raw: serde_json::Value =
            serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
        assert_eq!(raw["error"]["details"][1]["metadata"], metadata);
        let events = error.take_atomic_client_events();
        assert_eq!(events.len(), usize::from(!rotates));
        if let Some(event) = events.first() {
            assert_eq!(event.wire_event().unwrap().data(), &response);
        }
        let primary = fixture.store.primary();
        let account = if error_reason.is_some() {
            primary.wait_for_health(error_reason).await
        } else {
            primary.account()
        };
        assert_eq!(account.credential_state(), state);
        assert_eq!(account.last_error_reason(), error_reason);
        assert!(account.enabled());
        let standby = fixture
            .store
            .get_account(&ProviderAccountId::new("acct_standby").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(standby.credential_state(), CredentialState::Ready);
        assert_eq!(standby.last_error_reason(), None);
        if error_reason.is_some() {
            assert_eq!(
                fixture
                    .provider
                    .clone()
                    .execute(
                        request(false),
                        context(
                            crate::profile::Selection::default()
                                .resolve("2.34.0", None)
                                .frozen(),
                            CancellationToken::new()
                        )
                    )
                    .await
                    .err()
                    .unwrap()
                    .kind(),
                Kind::NoEligibleAccount
            );
        }
    }
}

#[tokio::test]
async fn first_not_found_allows_rotation_and_maps_to_502_without_marking_the_account() {
    for stream in [false, true] {
        let server = MockServer::start().await;
        let body = json!({"error":{"code":404,"status":"NOT_FOUND","message":"Requested entity was not found."}});
        Mock::given(path(if stream {
            "/v1internal:streamGenerateContent"
        } else {
            "/v1internal:generateContent"
        }))
        .respond_with(ResponseTemplate::new(404).set_body_json(&body))
        .expect(1)
        .mount(&server)
        .await;
        let fixture = Fixture::new(&server.uri());
        let error = fixture
            .provider
            .clone()
            .execute(
                request(stream),
                context(
                    crate::profile::Selection::default()
                        .resolve("2.37.0", None)
                        .frozen(),
                    CancellationToken::new(),
                ),
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert_eq!(error.kind(), Kind::PermissionDenied);
        assert_eq!(error.upstream_status(), Some(404));
        assert!(error.replay_is_safe());
        assert!(!error.retries_same_account());
        assert_eq!(
            error.pre_delivery_retry(),
            Some(PreDeliveryRetry::AccountRotation)
        );
        let response = error.client_visible_upstream_response().unwrap();
        assert_eq!(response.status(), 502);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(response.body()).unwrap(),
            json!({"error":{"code":502,"status":"UNAVAILABLE","message":ACCOUNT_ACCESS_MESSAGE}})
        );
        let raw = error.raw_upstream_error().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(raw.as_str()).unwrap(),
            body
        );
        assert_eq!(
            error.upstream_failure_fields().unwrap().code.as_deref(),
            Some("404")
        );
        // 给异步标记一次运行机会，确认首次 404 未写入健康状态
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let account = fixture.store.primary().account();
        assert_eq!(account.credential_state(), CredentialState::Ready);
        assert_eq!(account.last_error_reason(), None);
        assert!(fixture.store.cooldowns.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn untyped_and_sensitive_denials_cannot_change_account_state_or_escape_diagnostics() {
    for (typed, message) in [(false, "VALIDATION_REQUIRED"), (true, "fixture-access")] {
        let server = MockServer::start().await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error":{"status":"PERMISSION_DENIED","message":message,"details":[{"@type":if typed {"type.googleapis.com/google.rpc.ErrorInfo"} else {"unknown"},"reason":"VALIDATION_REQUIRED"}]}})))
            .expect(1).mount(&server).await;
        let fixture = Fixture::new(&server.uri());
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
        assert!(error.upstream_code().is_none());
        assert!(
            !String::from_utf8_lossy(error.client_visible_upstream_response().unwrap().body())
                .contains("fixture-access")
        );
        assert_eq!(error.raw_upstream_error().is_some(), !typed);
    }
}

#[tokio::test]
async fn resource_queries_share_denial_state_and_background_queries_stop() {
    for (quota, api_key) in [(false, false), (true, false), (false, true)] {
        let server = MockServer::start().await;
        Mock::given(path(if api_key {"/v1beta/models"} else {"/v1internal:loadCodeAssist"}))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"error":{"code":7,"status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}]}})))
            .expect(1).mount(&server).await;
        let fixture = Fixture::new(&server.uri());
        if api_key {
            fixture
                .store
                .use_api_key(&format!("{}/v1beta", server.uri()));
        }
        let account = fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .clone();
        if quota {
            assert!(fixture.quota.refresh(account.id()).await.is_err());
        } else {
            assert!(
                fixture
                    .catalog
                    .account_models(account.id(), CatalogQuery::Refresh)
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            fixture
                .store
                .primary()
                .loaded
                .lock()
                .unwrap()
                .account
                .last_error_reason(),
            Some(AccountErrorReason::AccountUnverified)
        );
        *fixture.store.primary().catalog.lock().unwrap() = None;
        if !api_key {
            fixture
                .quota
                .reconcile(&CancellationToken::new())
                .await
                .unwrap();
        }
        fixture
            .catalog
            .reconcile(&CancellationToken::new())
            .await
            .unwrap();
        fixture
            .catalog
            .account_models(account.id(), CatalogQuery::Read)
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn quota_capacity_and_symbolic_rpc_errors_keep_distinct_facts() {
    for (status, code, rpc, reason, kind, mapped) in [
        (
            429,
            Some(429),
            "RESOURCE_EXHAUSTED",
            "QUOTA_EXHAUSTED",
            Kind::QuotaExhausted,
            429,
        ),
        (
            429,
            Some(429),
            "RESOURCE_EXHAUSTED",
            "MODEL_CAPACITY_EXHAUSTED",
            Kind::RateLimited,
            429,
        ),
        (
            503,
            Some(503),
            "UNAVAILABLE",
            "MODEL_CAPACITY_EXHAUSTED",
            Kind::UpstreamCapacityUnavailable,
            503,
        ),
        (
            200,
            Some(8),
            "RESOURCE_EXHAUSTED",
            "RATE_LIMIT_EXCEEDED",
            Kind::RateLimited,
            429,
        ),
        (
            200,
            None,
            "PERMISSION_DENIED",
            "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
            Kind::PermissionDenied,
            403,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"error":{"code":code,"status":rpc,"message":"Rejected.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"30s"}]}})))
            .expect(1).mount(&server).await;
        let fixture = Fixture::new(&server.uri());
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
        assert_eq!(error.kind(), kind);
        assert_eq!(error.upstream_status(), Some(mapped));
        let response = error.client_visible_upstream_response().unwrap();
        let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["error"]["details"][1]["retryDelay"], "30.000000000s");
        assert!(
            response
                .headers()
                .iter()
                .any(|header| header.name() == "retry-after" && header.value().as_ref() == b"30")
        );
        assert_eq!(
            error.upstream_failure_fields().unwrap().code.as_deref(),
            Some(reason)
        );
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
            fixture.store.cooldowns.lock().unwrap().len(),
            usize::from(mapped != 403)
        );
    }
}

#[tokio::test]
async fn confirmed_model_quota_uses_reset_metadata_or_bounded_oauth_fallback() {
    use gateway_core::{provider_ports::ProviderCooldownScope, routing::UpstreamModelId};
    use std::time::{Duration, SystemTime};
    enum Cooldown {
        Fallback,
        RateLimit,
        Delay(Duration),
        Timestamp,
        Absent,
    }
    let reset = SystemTime::now() + Duration::from_secs(3600);
    let timestamp = chrono::DateTime::<chrono::Utc>::from(reset);
    for (oauth, reason, metadata, delay, header, expected) in [
        (
            true,
            "QUOTA_EXHAUSTED",
            json!({}),
            None,
            None,
            Cooldown::Fallback,
        ),
        (
            true,
            "QUOTA_EXHAUSTED",
            json!({"quotaResetDelay":"1h2m3.456s"}),
            Some("60s"),
            Some("900"),
            Cooldown::Delay(Duration::from_millis(3_723_456)),
        ),
        (
            true,
            "QUOTA_EXHAUSTED",
            json!({"quotaResetDelay":"167.621173ms"}),
            None,
            None,
            Cooldown::Delay(Duration::from_nanos(167_621_173)),
        ),
        (
            true,
            "QUOTA_EXHAUSTED",
            json!({"quotaResetTimeStamp":timestamp}),
            Some("2s"),
            None,
            Cooldown::Timestamp,
        ),
        (
            true,
            "QUOTA_EXHAUSTED",
            json!({"quotaResetDelay":"7s"}),
            Some("15s"),
            Some("90"),
            Cooldown::Delay(Duration::from_secs(90)),
        ),
        (
            true,
            "QUOTA_EXHAUSTED",
            json!({"quotaResetDelay":"bad","quotaResetTimeStamp":"bad"}),
            None,
            None,
            Cooldown::Fallback,
        ),
        (
            true,
            "RATE_LIMIT_EXCEEDED",
            json!({}),
            None,
            None,
            Cooldown::RateLimit,
        ),
        (
            true,
            "RATE_LIMIT_EXCEEDED",
            json!({"quotaResetDelay":"1h"}),
            None,
            None,
            Cooldown::Delay(Duration::from_secs(300)),
        ),
        (
            false,
            "QUOTA_EXHAUSTED",
            json!({}),
            None,
            None,
            Cooldown::Absent,
        ),
    ] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri());
        let endpoint = if oauth {
            "/v1internal:generateContent"
        } else {
            fixture
                .store
                .use_api_key(&format!("{}/v1beta", server.uri()));
            "/v1beta/models/fixture-model:generateContent"
        };
        let mut details = vec![
            json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason,"metadata":metadata}),
        ];
        if let Some(delay) = delay {
            details.push(
                json!({"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":delay}),
            );
        }
        let mut reply = ResponseTemplate::new(429).set_body_json(
            json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"fixture-access rejected","details":details}}),
        );
        if let Some(header) = header {
            reply = reply.insert_header("retry-after", header);
        }
        Mock::given(path(endpoint))
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        let before = SystemTime::now();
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
        let after = SystemTime::now();
        if oauth {
            // 模拟上游回显凭据，校验等待期限在正文脱敏之前已经提取
            assert!(error.raw_upstream_error().is_none());
        }
        let scope =
            ProviderCooldownScope::upstream_model(UpstreamModelId::new("fixture-model").unwrap());
        let cooldowns = fixture.store.cooldowns.lock().unwrap();
        assert!(
            !fixture
                .store
                .primary()
                .loaded
                .lock()
                .unwrap()
                .account
                .quota()
                .is_exhausted()
        );
        let range = match expected {
            Cooldown::Absent => {
                assert!(cooldowns.is_empty());
                continue;
            }
            Cooldown::Fallback => {
                assert_eq!(error.retry_after(), None);
                before + Duration::from_secs(300)..=after + Duration::from_secs(300)
            }
            Cooldown::RateLimit => {
                assert_eq!(error.retry_after(), None);
                before + Duration::from_secs(5)..=after + Duration::from_secs(5)
            }
            Cooldown::Delay(delay) => {
                assert_eq!(error.retry_after(), Some(delay));
                before + delay..=after + delay
            }
            Cooldown::Timestamp => reset..=reset + after.duration_since(before).unwrap(),
        };
        assert_eq!(cooldowns.len(), 1);
        assert_eq!(cooldowns[0].scope(), &scope);
        assert!(range.contains(&cooldowns[0].until()));
    }
}
