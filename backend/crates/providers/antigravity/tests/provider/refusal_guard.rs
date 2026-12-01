//! Antigravity 内容级 429 护栏与严格脱敏诊断单测

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::{StreamExt, future::BoxFuture};
use gateway_core::{
    engine::provider::{Provider, ProviderRequest},
    error::ProviderErrorKind,
    lifecycle::CancellationToken,
    operation::{GenerateRequest, Operation, ProtocolPayload},
    provider_ports::{
        ProviderRefusalGuardPort, ProviderStoreError, RefusalGuardDecision, RefusalGuardRecord,
    },
    routing::ProviderKind,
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
    .resolve("1.5.17")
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
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(bad_sse, "text/event-stream"),
        )
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    // 3) Next probe succeeds cleanly through normal EOF -> clears guard once.
    let ok_sse = "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}}\n\n";
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(ok_sse, "text/event-stream"),
        )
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
    assert!(!diags[0].contains(secret_prompt), "diagnostic must never contain user plaintext");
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
    assert!(saw_err2, "finishReason followed by in-stream error must surface error");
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
