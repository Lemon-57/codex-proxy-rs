//! Antigravity 内容级 429 护栏与严格脱敏诊断单测

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use futures::{StreamExt, future::BoxFuture};
use gateway_core::{
    engine::provider::{Provider, ProviderRequest},
    error::{ProviderError, ProviderErrorKind},
    lifecycle::CancellationToken,
    operation::{GenerateRequest, Operation, ProtocolPayload},
    provider_ports::{
        ProviderRefusalGuardPort, ProviderStoreError, RefusalGuardDecision, RefusalGuardRecord,
    },
    routing::ProviderKind,
    upstream::UpstreamSendState,
};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use crate::support::{Fixture, context, request};

#[derive(Default)]
struct GuardEntry {
    generation: u64,
    strikes: u32,
    blocked: bool,
}

#[derive(Default)]
struct MemoryRefusalGuard {
    entries: Mutex<BTreeMap<String, GuardEntry>>,
    clears: Mutex<usize>,
    checks: Mutex<usize>,
    diagnostics: Mutex<Vec<String>>,
}

impl MemoryRefusalGuard {
    fn force_probe_ready(&self) {
        let mut entries = self.entries.lock().unwrap();
        for entry in entries.values_mut() {
            entry.blocked = false;
        }
    }
}

impl ProviderRefusalGuardPort for MemoryRefusalGuard {
    fn check_or_acquire_probe<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        content_hmac: &'a str,
        _probe_lease: Duration,
    ) -> BoxFuture<'a, Result<RefusalGuardDecision, ProviderStoreError>> {
        let key = content_hmac.to_owned();
        Box::pin(async move {
            *self.checks.lock().unwrap() += 1;
            let entries = self.entries.lock().unwrap();
            match entries.get(&key) {
                None => Ok(RefusalGuardDecision::Allow),
                Some(entry) if entry.blocked => Ok(RefusalGuardDecision::Reject {
                    retry_after: Duration::from_secs(30),
                    generation: entry.generation,
                    strikes: entry.strikes,
                }),
                Some(entry) => Ok(RefusalGuardDecision::Probe {
                    generation: entry.generation,
                }),
            }
        })
    }

    fn record_bare_429<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        content_hmac: &'a str,
        ladder_secs: &'a [u64],
        _max_total_entries: usize,
        _max_tenant_entries: usize,
    ) -> BoxFuture<'a, Result<RefusalGuardRecord, ProviderStoreError>> {
        let key = content_hmac.to_owned();
        let ladder = ladder_secs.to_vec();
        Box::pin(async move {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.entry(key).or_default();
            entry.generation += 1;
            entry.strikes += 1;
            entry.blocked = true;
            let idx = (entry.strikes as usize)
                .saturating_sub(1)
                .min(ladder.len().saturating_sub(1));
            Ok(RefusalGuardRecord {
                generation: entry.generation,
                strikes: entry.strikes,
                cooldown: Duration::from_secs(ladder.get(idx).copied().unwrap_or(30)),
            })
        })
    }

    fn clear_if_generation<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        content_hmac: &'a str,
        expected_generation: u64,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        let key = content_hmac.to_owned();
        Box::pin(async move {
            let mut entries = self.entries.lock().unwrap();
            if entries
                .get(&key)
                .is_some_and(|entry| entry.generation == expected_generation)
            {
                entries.remove(&key);
                *self.clears.lock().unwrap() += 1;
                return Ok(true);
            }
            Ok(false)
        })
    }

    fn append_redacted_diagnostic<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        payload_json: &'a str,
        _max_entries: usize,
        _ttl: Duration,
    ) -> BoxFuture<'a, Result<(), ProviderStoreError>> {
        let payload = payload_json.to_owned();
        Box::pin(async move {
            self.diagnostics.lock().unwrap().push(payload);
            Ok(())
        })
    }
}

fn make_genai_request(stream: bool, tenant: &str, text: &str) -> ProviderRequest {
    let mut ctx_map = serde_json::Map::new();
    ctx_map.insert("stream".into(), json!(stream));
    ctx_map.insert("trusted_tenant_id".into(), json!(tenant));
    let body = json!({
        "contents": [{"role": "user", "parts": [{"text": text}]}],
        "requestId": format!("volatile-{}", uuid::Uuid::now_v7())
    });
    let op = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                .unwrap()
                .with_context(ctx_map),
        )
        .requiring_native_protocol(),
    );
    let candidate = request(stream).candidate().clone();
    ProviderRequest::new(op, candidate)
}

fn test_profile() -> gateway_core::account::OpaqueProviderData {
    crate::profile::Selection::parse(&crate::profile::object(json!({
        "client":"cli", "platform":"linux", "versionMode":"fixed", "clientVersion":"1.5.17"
    })))
    .unwrap()
    .resolve("1.5.17", None)
    .frozen()
}

#[tokio::test]
async fn finish_reason_followed_by_in_stream_error_never_clears_guard_and_diag_redacts_plaintext() {
    let upstream = MockServer::start().await;
    // 1) Initial bare 429 populates guard and writes redacted diagnostic.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {
                "code": 429,
                "message": "Resource has been exhausted (e.g. check quota).",
                "status": "RESOURCE_EXHAUSTED"
            }
        })))
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    // 2) Probe returns HTTP 200 SSE with finishReason frame THEN in-stream error frame.
    let bad_sse = concat!(
        "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}]}}\n\n",
        "data: {\"error\":{\"code\":429,\"message\":\"Resource has been exhausted (e.g. check quota).\",\"status\":\"RESOURCE_EXHAUSTED\"}}\n\n"
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(bad_sse, "text/event-stream"))
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    // 3) Next probe succeeds cleanly through normal EOF -> clears guard once.
    let ok_sse = "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}}\n\n";
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ok_sse, "text/event-stream"))
        .up_to_n_times(1)
        .mount(&upstream)
        .await;

    let guard = Arc::new(MemoryRefusalGuard::default());
    let fixture = Fixture::with_refusal_guard(&upstream.uri(), guard.clone());
    let secret_prompt = "TOP_SECRET_USER_PLAINTEXT_DO_NOT_LEAK";

    // Call 1: bare 429
    let mut stream1 = fixture
        .provider
        .clone()
        .execute(
            make_genai_request(true, "tenant_alpha", secret_prompt),
            context(test_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let err1 = stream1.next().await.unwrap().unwrap_err();
    assert_eq!(err1.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(err1.refusal_origin(), Some("upstream_bare_429"));
    drop(stream1);

    // Wait briefly for spawned async diagnostic task.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let diags = guard.diagnostics.lock().unwrap().clone();
    assert_eq!(diags.len(), 1);
    assert!(
        !diags[0].contains(secret_prompt),
        "diagnostic must never contain user plaintext"
    );
    assert!(diags[0].contains("\"event\":\"upstream_bare_429\""));

    // Call 2: Probe receives finishReason followed by in-stream error -> MUST NOT clear guard!
    guard.force_probe_ready();
    let mut stream2 = fixture
        .provider
        .clone()
        .execute(
            make_genai_request(true, "tenant_alpha", secret_prompt),
            context(test_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut saw_err2 = false;
    while let Some(item) = stream2.next().await {
        if item.is_err() {
            saw_err2 = true;
            break;
        }
    }
    drop(stream2);
    assert!(
        saw_err2,
        "finishReason followed by in-stream error must surface error"
    );
    assert_eq!(
        *guard.clears.lock().unwrap(),
        0,
        "finishReason -> in-stream error must perform ZERO guard clears"
    );

    // Call 3: Probe completes cleanly through EOF -> clears guard exactly once.
    guard.force_probe_ready();
    let mut stream3 = fixture
        .provider
        .clone()
        .execute(
            make_genai_request(true, "tenant_alpha", secret_prompt),
            context(test_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    while let Some(item) = stream3.next().await {
        let _ = item.unwrap();
    }
    drop(stream3);
    assert_eq!(*guard.clears.lock().unwrap(), 1);
}

const BARE_429_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
const OK_SSE: &str = "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}}\n\n";

fn enforce_policy() -> crate::provider::refusal_guard::RefusalGuardPolicy {
    crate::provider::refusal_guard::RefusalGuardPolicy {
        shadow_enabled: true,
        enforce_enabled: true,
    }
}

async fn mount_bare_429_then_ok(upstream: &MockServer) {
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_429_BODY, "application/json"))
        .up_to_n_times(1)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OK_SSE, "text/event-stream"))
        .mount(upstream)
        .await;
}

async fn drain_first_error(fixture: &Fixture, request: ProviderRequest) -> ProviderError {
    let mut stream = fixture
        .provider
        .clone()
        .execute(request, context(test_profile(), CancellationToken::new()))
        .await
        .unwrap();
    let error = stream.next().await.unwrap().unwrap_err();
    drop(stream);
    error
}

async fn drain_ok(fixture: &Fixture, request: ProviderRequest) {
    let mut stream = fixture
        .provider
        .clone()
        .execute(request, context(test_profile(), CancellationToken::new()))
        .await
        .unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
}

fn assert_local_guard_error(error: &ProviderError) {
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.refusal_origin(), Some("local_guard"));
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(
        error.upstream_status(),
        None,
        "local guard must never pollute upstream_status_code"
    );
    assert_eq!(error.retry_after(), Some(Duration::from_secs(30)));
    assert!(error.retry_is_prohibited());
    assert_eq!(
        error
            .client_visible_upstream_response()
            .map(gateway_core::error::ClientVisibleUpstreamResponse::status),
        Some(429)
    );
    assert!(!crate::transport::is_bare_generic_429(error));
    assert!(crate::transport::is_local_guard_refusal(error));
}

#[test]
fn local_guard_429_keeps_client_429_without_upstream_status() {
    let error = crate::transport::local_guard_429(Duration::from_secs(30));
    assert_local_guard_error(&error);
    // 上游真实裸 429 仍保持上游状态与裸 429 判定，不会被误判为本地护栏
    let upstream = ProviderError::new(ProviderErrorKind::RateLimited, UpstreamSendState::Sent)
        .with_status(429)
        .with_retry_prohibited()
        .with_refusal_origin("upstream_bare_429");
    assert!(crate::transport::is_bare_generic_429(&upstream));
    assert!(!crate::transport::is_local_guard_refusal(&upstream));
}

#[tokio::test]
async fn enforced_reject_short_circuits_before_account_selection() {
    let upstream = MockServer::start().await;
    mount_bare_429_then_ok(&upstream).await;
    let guard = Arc::new(MemoryRefusalGuard::default());
    let fixture =
        Fixture::with_refusal_guard_policy(&upstream.uri(), guard.clone(), enforce_policy());
    let prompt = "pre-selection guard prompt";

    // 首次：选号前判定 Allow 一次（终端不得重复判定），上游裸 429 写入护栏
    let first = drain_first_error(&fixture, make_genai_request(true, "tenant_pre", prompt)).await;
    assert_eq!(first.refusal_origin(), Some("upstream_bare_429"));
    assert_eq!(*guard.checks.lock().unwrap(), 1);
    assert_eq!(fixture.store.active_leases(), 0);

    let claims = fixture.store.claims.load(Ordering::SeqCst);
    let reads = fixture.store.scheduling_reads.load(Ordering::SeqCst);
    let sent = upstream.received_requests().await.unwrap().len();

    // 再次：强制模式下护栏在 select_account 之前直接拒绝
    let Err(error) = fixture
        .provider
        .clone()
        .execute(
            make_genai_request(true, "tenant_pre", prompt),
            context(test_profile(), CancellationToken::new()),
        )
        .await
    else {
        panic!("enforced refusal guard must reject before returning a stream");
    };
    assert_local_guard_error(&error);
    assert_eq!(*guard.checks.lock().unwrap(), 2);
    assert_eq!(
        fixture.store.claims.load(Ordering::SeqCst),
        claims,
        "no account admission/lease claim may happen"
    );
    assert_eq!(
        fixture.store.scheduling_reads.load(Ordering::SeqCst),
        reads,
        "no account scheduling read may happen"
    );
    assert_eq!(fixture.store.active_leases(), 0);
    assert_eq!(upstream.received_requests().await.unwrap().len(), sent);
}

#[tokio::test]
async fn pre_selection_probe_is_reused_without_second_acquire() {
    let upstream = MockServer::start().await;
    mount_bare_429_then_ok(&upstream).await;
    let guard = Arc::new(MemoryRefusalGuard::default());
    let fixture =
        Fixture::with_refusal_guard_policy(&upstream.uri(), guard.clone(), enforce_policy());
    let prompt = "probe reuse prompt";

    drain_first_error(&fixture, make_genai_request(true, "tenant_probe", prompt)).await;
    guard.force_probe_ready();
    drain_ok(&fixture, make_genai_request(true, "tenant_probe", prompt)).await;

    assert_eq!(
        *guard.checks.lock().unwrap(),
        2,
        "each request must acquire the single-flight probe exactly once"
    );
    assert_eq!(*guard.clears.lock().unwrap(), 1);
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn shadow_only_reject_still_reaches_upstream() {
    let upstream = MockServer::start().await;
    mount_bare_429_then_ok(&upstream).await;
    let guard = Arc::new(MemoryRefusalGuard::default());
    let fixture = Fixture::with_refusal_guard_policy(
        &upstream.uri(),
        guard.clone(),
        crate::provider::refusal_guard::RefusalGuardPolicy::default(),
    );
    let prompt = "shadow prompt";

    drain_first_error(&fixture, make_genai_request(true, "tenant_shadow", prompt)).await;
    drain_ok(&fixture, make_genai_request(true, "tenant_shadow", prompt)).await;
    assert_eq!(*guard.checks.lock().unwrap(), 2);
    assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
}

fn rewritten_genai_request(text: &str) -> ProviderRequest {
    let mut ctx_map = serde_json::Map::new();
    ctx_map.insert("stream".into(), json!(true));
    ctx_map.insert("trusted_tenant_id".into(), json!("tenant_rewrite"));
    let body = json!({
        "systemInstruction": {"parts": [{"text": "Preserve the caller rules."}]},
        "contents": [{"role": "user", "parts": [{"text": text}]}]
    });
    let op = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                .unwrap()
                .with_context(ctx_map),
        )
        .requiring_native_protocol(),
    );
    ProviderRequest::new(op, request(true).candidate().clone())
}

fn rewrite_context() -> gateway_core::engine::AttemptContext {
    let request_context = gateway_core::engine::RequestAttemptContext::new(
        gateway_core::engine::ModelRequestId::new("req_rewrite").unwrap(),
        gateway_core::policy::ClientApiKeyId::new("key_fixture").unwrap(),
    )
    .with_request_profile(Some(test_profile()))
    .with_prompt_rewrite_rules(
        gateway_core::settings::prompt_rewrite::CompiledPromptRewrite::new(
            serde_json::from_value(json!([{
                "name": "rewrite",
                "matchMode": "regex",
                "pattern": "(?i)Preserve",
                "replacement": "Apply"
            }]))
            .unwrap(),
        )
        .unwrap()
        .for_provider(&ProviderKind::new("antigravity").unwrap()),
    )
    .with_middleware(
        None,
        Default::default(),
        "genai".to_owned(),
        gateway_core::engine::execution::ClientTransport::HttpSse,
    );
    crate::support::context_with_request(request_context, CancellationToken::new())
}

#[tokio::test]
async fn rewritten_body_falls_back_to_post_selection_guard() {
    let upstream = MockServer::start().await;
    mount_bare_429_then_ok(&upstream).await;
    let guard = Arc::new(MemoryRefusalGuard::default());
    let fixture =
        Fixture::with_refusal_guard_policy(&upstream.uri(), guard.clone(), enforce_policy());

    // 中间件改写正文后，键不同于选号前键：选号前 + 终端各判定一次，裸 429 记在最终正文键上
    let mut first = fixture
        .provider
        .clone()
        .execute(rewritten_genai_request("rewrite prompt"), rewrite_context())
        .await
        .unwrap();
    let first_error = first.next().await.unwrap().unwrap_err();
    drop(first);
    assert_eq!(first_error.refusal_origin(), Some("upstream_bare_429"));
    assert_eq!(*guard.checks.lock().unwrap(), 2);
    let sent = upstream.received_requests().await.unwrap().len();

    // 再次：选号前键无记录而放行，终端对最终正文二次检查并拒绝，不发送上游
    let mut second = fixture
        .provider
        .clone()
        .execute(rewritten_genai_request("rewrite prompt"), rewrite_context())
        .await
        .unwrap();
    let error = second.next().await.unwrap().unwrap_err();
    drop(second);
    assert_local_guard_error(&error);
    assert_eq!(*guard.checks.lock().unwrap(), 4);
    assert_eq!(upstream.received_requests().await.unwrap().len(), sent);
    assert_eq!(fixture.store.active_leases(), 0);
}

#[test]
fn redacted_diagnostic_reports_structure_without_plaintext() {
    let secret = "SYSTEM_SECRET_PLAINTEXT_MARKER";
    let body = json!({
        "systemInstruction": {"parts": [
            {"text": format!("You are Claude Code. {secret}")},
            {"text": "x-anthropic-billing-header: cc_version=1"}
        ]},
        "contents": [{"role": "user", "parts": [{"text": "hello opencode"}]}],
        "generationConfig": {
            "maxOutputTokens": 65536,
            "temperature": 0.2,
            "thinkingConfig": {"thinkingLevel": "HIGH"},
            "responseMimeType": "application/json",
            "responseSchema": {"type": "object"},
            "evil key with spaces SYSTEM_SECRET_PLAINTEXT_MARKER": 1
        },
        "safetySettings": [{"category": "a"}, {"category": "b"}, {"category": "c"}]
    });
    let raw = serde_json::to_vec(&body).unwrap();
    let diag = crate::provider::refusal_guard::build_redacted_diagnostic_json(
        "gemini-model",
        "streamGenerateContent",
        "upstream_bare_429",
        &raw,
        "0123456789abcdef0123456789abcdef",
        "tenanthash",
    );
    assert!(
        !diag.contains(secret),
        "diagnostic must never contain plaintext"
    );
    assert!(!diag.contains("You are"));
    let value: serde_json::Value = serde_json::from_str(&diag).unwrap();
    // 既有字段保持
    for key in [
        "ts",
        "event",
        "tenant_hmac",
        "content_hmac",
        "inbound_hmac",
        "model",
        "operation",
        "rewrite_version",
        "size_bucket",
        "role_hist",
        "part_hist",
        "tool_count",
        "tool_schema_size_bucket",
        "tool_schema_depth",
        "detector_hits",
        "turn_prefix_hmacs",
    ] {
        assert!(value.get(key).is_some(), "missing legacy field {key}");
    }
    assert_eq!(value["body_bytes"], raw.len());
    assert_eq!(value["has_system_instruction"], true);
    assert_eq!(value["system_size_bucket"], "0-4k");
    assert_eq!(
        value["generation_config_keys"],
        json!([
            "_unknown",
            "maxOutputTokens",
            "responseMimeType",
            "responseSchema",
            "temperature",
            "thinkingConfig"
        ])
    );
    assert_eq!(value["max_output_tokens"], 65536);
    assert_eq!(value["thinking_level"], "high");
    assert_eq!(value["response_mime_type"], "application/json");
    assert_eq!(value["has_response_schema"], true);
    assert_eq!(value["safety_settings_count"], 3);
    let hits = value["detector_hits"].as_array().unwrap();
    assert!(hits.contains(&json!("claude_code:sys:p0")));
    assert!(hits.contains(&json!("billing_header:sys:p1")));
    assert!(hits.contains(&json!("opencode:c0:p0")));
}

#[test]
fn redacted_diagnostic_drops_unsafe_tokens_and_defaults_when_absent() {
    let body = json!({
        "system_instruction": {"parts": []},
        "contents": [{"role": "USER_SECRET_ROLE", "parts": [{"text": "hi", "CUSTOM_SECRET_PART_KEY": "x"}]}],
        "generation_config": {
            "max_output_tokens": 128,
            "sk_secret_custom_key": 1,
            "thinking_config": {"thinking_level": "sk-proj-secret123"},
            "response_mime_type": "c2VjcmV0X2Jhc2U2NF90b2tlbg==",
            "response_json_schema": {"type": "string"}
        }
    });
    let raw = serde_json::to_vec(&body).unwrap();
    let diag = crate::provider::refusal_guard::build_redacted_diagnostic_json(
        "m",
        "generateContent",
        "upstream_bare_429",
        &raw,
        "abc",
        "t",
    );
    assert!(!diag.contains("USER_SECRET_ROLE"));
    assert!(!diag.contains("CUSTOM_SECRET_PART_KEY"));
    assert!(!diag.contains("sk_secret_custom_key"));
    assert!(!diag.contains("sk-proj-secret123"));
    assert!(!diag.contains("c2VjcmV0X2Jhc2U2NF90b2tlbg"));
    let value: serde_json::Value = serde_json::from_str(&diag).unwrap();
    assert_eq!(value["role_hist"], json!({"other": 1}));
    assert_eq!(value["part_hist"], json!({"other": 1, "text": 1}));
    assert_eq!(
        value["generation_config_keys"],
        json!([
            "_unknown",
            "max_output_tokens",
            "response_json_schema",
            "response_mime_type",
            "thinking_config"
        ])
    );
    assert_eq!(value["has_system_instruction"], false);
    assert_eq!(value["system_size_bucket"], "0");
    assert_eq!(value["max_output_tokens"], 128);
    assert!(value["thinking_level"].is_null());
    assert!(value["response_mime_type"].is_null());
    assert_eq!(value["has_response_schema"], true);
    assert_eq!(value["safety_settings_count"], 0);

    let empty = crate::provider::refusal_guard::build_redacted_diagnostic_json(
        "m",
        "generateContent",
        "upstream_bare_429",
        b"not json",
        "abc",
        "t",
    );
    let value: serde_json::Value = serde_json::from_str(&empty).unwrap();
    assert_eq!(value["body_bytes"], 8);
    assert_eq!(value["has_system_instruction"], false);
    assert_eq!(value["system_size_bucket"], "0");
    assert_eq!(value["generation_config_keys"], json!([]));
    assert!(value["max_output_tokens"].is_null());
    assert_eq!(value["has_response_schema"], false);
}
