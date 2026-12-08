//! 通过回环 HTTP 验证授权凭据、原生请求与响应透传

use crate::{
    credential::refreshed_credential,
    profile::{self, ReleaseService},
    transport::{self, CloudCodeClient},
};
use futures::{StreamExt, TryStreamExt};
use gateway_core::{
    error::ProviderErrorKind,
    event::{EventSequenceValidator, GatewayEvent},
    lifecycle::{CancellationToken, Deadline},
    routing::UpstreamModelId,
};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

fn unary_response_context() -> transport::ResponseContext {
    transport::ResponseContext {
        stream: false,
        model: UpstreamModelId::new("gemini-fixture").unwrap(),
        deadline: Deadline::default(),
        cancel: CancellationToken::new(),
        token: "fixture-access".into(),
        pricing: None,
        started_at: std::time::Instant::now(),
    }
}

fn genai_sse(frames: &[serde_json::Value]) -> String {
    frames
        .iter()
        .map(|frame| format!("data: {{\"response\":{frame}}}\n\n"))
        .collect()
}

#[tokio::test]
async fn forced_unary_sse_aggregates_once_after_a_valid_finish() {
    let server = MockServer::start().await;
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &profile::Selection::default().resolve("2.34.0", None),
    )
    .unwrap();
    let frames = [
        json!({"responseId":"","candidates":[{"content":{"parts":[{"text":""}]}}]}),
        serde_json::from_str(r#"{"responseId":"first","modelVersion":"model-version","createTime":"original-time","extra":98765432109876543210987654,"candidates":[{"index":0,"content":{"parts":[{"text":"think ","thought":true}]}},{"index":1,"content":{"parts":[{"text":"other"}]},"finishReason":"STOP"}]}"#).unwrap(),
        json!({"candidates":[{"content":{"parts":[{"text":"carefully","thought":true}]}}]}),
        json!({"candidates":[{"content":{"parts":[{"text":"","thought_signature":"thinking-sig"},{"text":"he"}]}}],"usageMetadata":{"promptTokenCount":4}}),
        json!({"candidates":[{"content":{"parts":[{"text":"llo"},{"functionCall":{"name":"lookup","args":{"id":1}}}]}}]}),
        json!({"responseId":"later","modelVersion":"later-version","createTime":"later-time","candidates":[{"content":{"parts":[{"text":"","thoughtSignature":"tool-sig"}]},"finishReason":"STOP","finishMessage":"finished","safetyRatings":[{"category":"fixture"}]}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}),
    ];
    Mock::given(method("POST"))
        .and(path("/v1internal:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(genai_sse(&frames), "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let response = client
        .generate_with_options(
            "project",
            "gemini-fixture",
            "fixture-access",
            b"{}",
            transport::GenerateMode::Json,
            &[],
            transport::GenerateRequestOptions {
                compat: transport::WireCompatOptions {
                    force_upstream_sse: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let events = transport::events_from_upstream(response, unary_response_context(), true)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let mut validator = EventSequenceValidator::default();
    for fact in events.iter().flat_map(|event| event.canonical_facts()) {
        validator.observe(fact).unwrap();
    }
    validator.finish().unwrap();
    assert_eq!(events.len(), 2);
    let wire = events[0].wire_event().unwrap();
    assert!(wire.raw_sse_frame().is_none());
    let merged: serde_json::Value = serde_json::from_slice(wire.raw_json_body().unwrap()).unwrap();
    assert_eq!(merged["responseId"], "first");
    assert_eq!(merged["modelVersion"], "model-version");
    assert_eq!(merged["createTime"], "original-time");
    assert_eq!(merged["extra"].to_string(), "98765432109876543210987654");
    assert_eq!(
        merged["candidates"][0]["content"],
        json!({"role":"model","parts":[
            {"text":"think carefully","thought":true,"thought_signature":"thinking-sig"},
            {"text":"hello"},
            {"functionCall":{"name":"lookup","args":{"id":1}},"thoughtSignature":"tool-sig"}
        ]})
    );
    assert_eq!(merged["candidates"][0]["finishReason"], "STOP");
    assert_eq!(merged["candidates"][0]["finishMessage"], "finished");
    assert_eq!(
        merged["candidates"][0]["safetyRatings"],
        json!([{"category":"fixture"}])
    );
    assert_eq!(
        merged["candidates"][1]["content"]["parts"],
        json!([{"text":"other"}])
    );
    assert_eq!(
        merged["usageMetadata"],
        frames.last().unwrap()["usageMetadata"]
    );
    assert!(matches!(events[0].canonical_facts(),
        [GatewayEvent::Started(_), GatewayEvent::ContentAdded(_), GatewayEvent::TextDelta(delta), GatewayEvent::Usage(usage)]
            if delta.text == "hello" && usage.input_tokens == Some(4) && usage.output_tokens == Some(2)));
    let timings = events[0].response_observation().unwrap().timings();
    assert!(timings.first_reasoning_ms.is_some());
    assert!(timings.first_text_ms.is_some());
}

#[tokio::test]
async fn unary_sse_reports_embedded_refusals_and_incomplete_streams_without_a_wire_event() {
    let server = MockServer::start().await;
    let in_progress = json!({"candidates":[{"content":{"parts":[{"text":"partial"}]}}]});
    let bare_429 = concat!(
        r#"data: {"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted (e.g. check quota)."}}"#,
        "\n\n"
    );
    for (body, kind, bare, placeholder) in [
        (
            format!(
                "{}{bare_429}",
                genai_sse(std::slice::from_ref(&in_progress))
            ),
            ProviderErrorKind::RateLimited,
            true,
            false,
        ),
        (
            genai_sse(&[
                json!({"candidates":[{"content":{"parts":[{"text":""}]}}],"usageMetadata":{"promptTokenCount":4}}),
            ]),
            ProviderErrorKind::Protocol,
            false,
            true,
        ),
        (
            genai_sse(&[in_progress]),
            ProviderErrorKind::Protocol,
            false,
            false,
        ),
        (String::new(), ProviderErrorKind::Protocol, false, false),
    ] {
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let response = reqwest::get(server.uri()).await.unwrap();
        let results = transport::events_from_upstream(response, unary_response_context(), true)
            .collect::<Vec<_>>()
            .await;
        assert_eq!(results.len(), 2);
        let observation = results[0].as_ref().unwrap();
        assert!(!observation.has_client_event());
        assert_eq!(
            observation.response_observation().unwrap().status_code(),
            Some(200)
        );
        let error = results[1].as_ref().unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(transport::is_bare_generic_429(error), bare);
        assert_eq!(transport::is_placeholder_only_eof(error), placeholder);
    }
}

#[tokio::test]
async fn unary_sse_reports_cancellation_and_deadline_while_waiting_for_body() {
    let stalled_response = || -> reqwest::Response {
        let pending = futures::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
        http::Response::new(reqwest::Body::wrap_stream(pending)).into()
    };
    let mut context = unary_response_context();
    context.deadline = Deadline::from(std::time::SystemTime::UNIX_EPOCH);
    context.cancel.cancel();
    let result = transport::events_from_upstream(stalled_response(), context, true)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert_eq!(result.kind(), ProviderErrorKind::Cancelled);

    let mut context = unary_response_context();
    context.deadline = Deadline::from(std::time::SystemTime::UNIX_EPOCH);
    let result = transport::events_from_upstream(stalled_response(), context, true)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert_eq!(result.kind(), ProviderErrorKind::Timeout);
}

#[tokio::test]
async fn normalized_signature_retry_keeps_cascade_and_changes_attempt_id() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error":{
            "code":400,"status":"INVALID_ARGUMENT","message":"Corrupted thought signature."
        }})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("", "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &profile::Selection::default().resolve("2.34.0", None),
    )
    .unwrap();
    client.generate_with_options(
        "project", "gemini-fixture", "fixture-access",
        br#"{"contents":[{"role":"model","parts":[{"text":"thinking","thought":true,"thoughtSignature":"old-signature"}]}]}"#,
        transport::GenerateMode::Chat { stream: false }, &[],
        transport::GenerateRequestOptions {
            compat: transport::WireCompatOptions { force_upstream_sse: true, normalize_wire_format: true },
            ..Default::default()
        },
    ).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let first: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let second: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    let first_id: Vec<_> = first["requestId"].as_str().unwrap().split('/').collect();
    let second_id: Vec<_> = second["requestId"].as_str().unwrap().split('/').collect();
    assert_eq!(first_id[1], second_id[1]);
    assert_ne!(first_id[3], second_id[3]);
    assert_eq!(
        first["request"]["generationConfig"]["maxOutputTokens"],
        65_536
    );
    assert_eq!(
        first["request"]["contents"][0]["parts"][0]["thoughtSignature"],
        "old-signature"
    );
    assert_eq!(
        second["request"]["contents"][0]["parts"][0]["thoughtSignature"],
        "skip_thought_signature_validator"
    );
}

#[tokio::test]
async fn oauth_refresh_and_native_generate_preserve_grant_profile_and_wire_payload() {
    let server = MockServer::start().await;
    let (origin, access_token) = refreshed_credential(&server).await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let user_agent = "antigravity/hub/2.37.0 (aidev_client; os_type=darwin; arch=arm64)";
    let client = CloudCodeClient::new(&origin, None, &profile).unwrap();
    let post = |p| {
        Mock::given(method("POST"))
            .and(path(p))
            .and(header("authorization", "Bearer renewed-access"))
            .and(header("user-agent", user_agent))
            .and(header("accept", "*/*"))
            .and(header("accept-encoding", "gzip"))
    };
    post("/v1internal:loadCodeAssist")
        .respond_with(
            compressed_response(
                200,
                br#"{"cloudaicompanionProject":"project-1"}"#,
                "application/json",
            )
            .await,
        )
        .expect(1)
        .mount(&server)
        .await;
    post("/v1internal:fetchAvailableModels")
        .and(wiremock::matchers::body_json(
            json!({"project":"project-1"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":{"fixture-model":{"displayName":"Fixture Model"}}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let catalog = client.catalog(&access_token).await.unwrap();
    assert_eq!(catalog.models["fixture-model"].name(), "Fixture Model");
    let body=br#"{ "contents":[{"parts":[{"functionResponse":{"name":"lookup","response":{"x":1}},"thoughtSignature":"opaque"}]}],"unknown":98765432109876543210987654,"systemInstruction":{"parts":[{"text":"You are Claude Code."}]},"system_instruction":{"parts":[{"text":"old"}]} }"#;
    let reply = r#"{ "responseId":"r","candidates":[{"content":{"parts":[{"text":"hidden","thought":true},{"text":"ok"},{"functionCall":{"name":"lookup","args":{"text":"not output"}}}]},"finishReason":"STOP"},{"index":1,"content":{"parts":[{"text":"other candidate"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2},"extra":98765432109876543210987654 }"#;
    let received_body = move |r: &wiremock::Request| {
        let envelope: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_slice(&r.body).unwrap();
        let request: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_str(envelope["request"].get()).unwrap();
        let original: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_slice(body).unwrap();
        let system: serde_json::Value =
            serde_json::from_str(request["systemInstruction"].get()).unwrap();
        request["unknown"].get() == original["unknown"].get()
            && !request.contains_key("system_instruction")
            && system["parts"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("You are Antigravity,")
            && system["parts"][1]["text"]
                .as_str()
                .unwrap()
                .starts_with("=== SESSION MODE: CALLER-MANAGED ===")
            && system["parts"].as_array().unwrap().len() == 2
            && {
                let contents: serde_json::Value =
                    serde_json::from_str(request["contents"].get()).unwrap();
                let orig_contents: serde_json::Value =
                    serde_json::from_str(original["contents"].get()).unwrap();
                contents[0]["role"] == "user"
                    && contents[0]["parts"][0]["text"]
                        .as_str()
                        .unwrap()
                        .starts_with("Client-provided guidance")
                    && contents[0]["parts"][1]["text"] == "You are an AI coding agent."
                    && contents[1] == orig_contents[0]
            }
    };
    post("/v1internal:generateContent")
        .and(received_body)
        .respond_with(
            compressed_response(
                200,
                format!(r#"{{"response":{reply}}}"#).as_bytes(),
                "application/json",
            )
            .await,
        )
        .expect(1)
        .mount(&server)
        .await;
    post("/v1internal:streamGenerateContent")
        .and(query_param("alt", "sse"))
        .and(received_body)
        .respond_with(
            compressed_response(
                200,
                format!("id: evt-1\ndata: {{\"response\":{reply}}}\n\n").as_bytes(),
                "text/event-stream",
            )
            .await,
        )
        .expect(1)
        .mount(&server)
        .await;
    for stream in [false, true] {
        let res = client
            .generate(
                catalog.project.as_deref().unwrap(),
                "fixture-model",
                &access_token,
                body,
                stream.into(),
                &[],
            )
            .await
            .unwrap();
        let events = transport::events(
            res,
            transport::ResponseContext {
                stream,
                model: UpstreamModelId::new("fixture-model").unwrap(),
                deadline: Deadline::default(),
                cancel: CancellationToken::new(),
                token: access_token.clone(),
                pricing: None,
                started_at: std::time::Instant::now(),
            },
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
        let facts: Vec<_> = events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .collect();
        let mut validator = EventSequenceValidator::default();
        for fact in &facts {
            validator.observe(fact).unwrap();
        }
        assert!(matches!(facts.first(), Some(GatewayEvent::Started(_))));
        assert!(facts.iter().any(|fact| matches!(fact, GatewayEvent::Usage(u) if u.input_tokens == Some(4) && u.output_tokens == Some(2))));
        let text: String = facts
            .iter()
            .filter_map(|fact| match fact {
                GatewayEvent::TextDelta(delta) => Some(delta.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "ok");
        assert!(matches!(
            events.last().unwrap().canonical_facts(),
            [GatewayEvent::Completed(_)]
        ));
        let wire = events[0].wire_event().unwrap();
        if stream {
            assert!(
                std::str::from_utf8(wire.raw_sse_frame().unwrap())
                    .unwrap()
                    .contains(&format!("id: evt-1\ndata: {reply}\n\n"))
            );
        } else {
            assert_eq!(wire.raw_json_body().unwrap().as_ref(), reply.as_bytes());
        }
    }
}

#[tokio::test]
async fn streamed_text_is_projected_once_across_native_frames() {
    let server = MockServer::start().await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let frames = [
        json!({"candidates":[{"content":{"parts":[{"text":""}]}}]}),
        json!({"responseId":"r","candidates":[{"content":{"parts":[{"text":"hidden","thought":true}]}}]}),
        json!({"candidates":[{"index":1,"content":{"parts":[{"text":"other"}]},"finishReason":"STOP"},{"index":0,"content":{"parts":[{"text":"O"}]}}]}),
        json!({"candidates":[{"index":0,"content":{"parts":[{"text":"K"}]},"finishReason":"STOP"}]}),
        json!({"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}}),
    ];
    let body: String = frames
        .iter()
        .map(|frame| format!("data: {{\"response\":{frame}}}\n\n"))
        .collect();
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let response = client
        .generate("p", "m", "fixture", b"{}", true.into(), &[])
        .await
        .unwrap();
    let events = transport::events(
        response,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("m").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "fixture".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let mut validator = EventSequenceValidator::default();
    let mut text = String::new();
    let mut content_count = 0;
    for fact in events.iter().flat_map(|event| event.canonical_facts()) {
        validator.observe(fact).unwrap();
        match fact {
            GatewayEvent::ContentAdded(_) => content_count += 1,
            GatewayEvent::TextDelta(delta) => text.push_str(&delta.text),
            _ => {}
        }
    }
    assert_eq!(content_count, 1);
    assert_eq!(text, "OK");
    let timings: Vec<_> = events
        .iter()
        .filter_map(|event| event.response_observation())
        .map(|observation| observation.timings())
        .collect();
    assert!(timings[0].headers_ms.is_some());
    assert!(timings[0].first_event_ms.is_some());
    assert!(timings[0].first_token_ms.is_none());
    assert!(timings[1].first_reasoning_ms.is_some());
    assert!(timings[1].first_text_ms.is_none());
    assert!(timings[2].first_text_ms.is_some());
    let wire: Vec<_> = events
        .iter()
        .filter_map(|event| event.wire_event())
        .collect();
    assert_eq!(wire.len(), frames.len());
    for (wire, frame) in wire.iter().zip(frames) {
        assert_eq!(
            wire.raw_sse_frame().unwrap().as_ref(),
            format!("data: {frame}\n\n").as_bytes()
        );
    }
}

#[tokio::test]
async fn incomplete_native_stream_and_redirect_are_rejected() {
    let server = MockServer::start().await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    Mock::given(path("/v1internal:streamGenerateContent")).respond_with(ResponseTemplate::new(200).set_body_raw("data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}}\n\n","text/event-stream")).mount(&server).await;
    let res = client
        .generate("p", "m", "fixture", b"{}", true.into(), &[])
        .await
        .unwrap();
    let result = transport::events(
        res,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("m").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "fixture".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .try_collect::<Vec<_>>()
    .await;
    assert_eq!(
        result.unwrap_err().kind(),
        gateway_core::error::ProviderErrorKind::Protocol
    );
    let other = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", other.uri()))
        .mount(&server)
        .await;
    assert!(
        client
            .generate("p", "m", "fixture", b"{}", false.into(), &[])
            .await
            .is_err()
    );
    assert!(other.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn incomplete_stream_never_emits_a_calculated_cost() {
    let server = MockServer::start().await;
    let frame = json!({"response":{
        "candidates":[{"content":{"parts":[{"text":"partial"}]}}],
        "usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":20}
    }});
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {frame}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let response = reqwest::get(server.uri()).await.unwrap();
    let events = transport::events(
        response,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("fixture-model").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "fixture".into(),
            pricing: Some(crate::billing_tests::pricing()),
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await;
    assert_eq!(
        events.last().unwrap().as_ref().unwrap_err().kind(),
        gateway_core::error::ProviderErrorKind::Protocol
    );
    assert!(
        !events
            .iter()
            .filter_map(|event| event.as_ref().ok())
            .flat_map(|event| event.canonical_facts())
            .any(|fact| matches!(fact, GatewayEvent::CalculatedCost(_)))
    );
}

async fn compressed_response(status: u16, body: &[u8], media: &str) -> ResponseTemplate {
    use tokio::io::AsyncWriteExt;
    let mut compressed = Vec::new();
    // 覆盖多个 gzip member，后半段包含协议完成与用量，不能被解码器提前截断
    for part in body.chunks(body.len().div_ceil(2)) {
        let mut encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
        encoder.write_all(part).await.unwrap();
        encoder.shutdown().await.unwrap();
        compressed.extend(encoder.into_inner());
    }
    ResponseTemplate::new(status)
        .insert_header("content-encoding", "gzip")
        .set_body_raw(compressed, media)
}

#[tokio::test]
async fn compressed_control_responses_keep_errors_and_decoded_size_limits() {
    use gateway_core::error::ProviderErrorKind;
    let server = MockServer::start().await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    Mock::given(path("/v1internal:loadCodeAssist"))
        .respond_with(
            compressed_response(
                429,
                br#"{"error":{"message":"fixture quota"}}"#,
                "application/json",
            )
            .await,
        )
        .mount(&server)
        .await;
    let error = client.catalog("fixture").await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.upstream_status(), Some(429));
    server.reset().await;
    Mock::given(path("/v1internal:loadCodeAssist"))
        .respond_with(
            compressed_response(200, &vec![b' '; 8 * 1024 * 1024 + 1], "application/json").await,
        )
        .mount(&server)
        .await;
    let error = client.catalog("fixture").await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::MessageTooBig);
    server.reset().await;
    Mock::given(path("/v1internal:loadCodeAssist"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-encoding", "gzip")
                .set_body_raw("invalid gzip", "application/json"),
        )
        .mount(&server)
        .await;
    let error = client.catalog("fixture").await.err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::Transport);
}

#[tokio::test]
async fn tool_schema_bad_request_exposes_only_the_fixed_hint() {
    let server = MockServer::start().await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let schema_path =
        "request.tools[0].function_declarations[1].parameters.properties[6].value.any_of[1]";
    for (location, visible) in [(schema_path, true), ("request.generation_config", false)] {
        let body = json!({"error":{
            "code":400, "status":"INVALID_ARGUMENT", "message":"private fixture text",
            "details":[{"@type":"type.googleapis.com/google.rpc.BadRequest","fieldViolations":[{
                "field":location,
                "description":format!("Invalid JSON payload received. Unknown name \"propertyNames\" at '{location}': Cannot find field.")
            }]}]
        }});
        server.reset().await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(400).set_body_json(&body))
            .mount(&server)
            .await;
        let error = client
            .generate(
                "project",
                "fixture-model",
                "fixture-access",
                b"{}",
                false.into(),
                &[],
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.upstream_status(), Some(400));
        assert_eq!(
            error.send_state(),
            gateway_core::upstream::UpstreamSendState::Sent
        );
        assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
        assert!(
            error
                .raw_upstream_error()
                .unwrap()
                .as_str()
                .contains("private fixture text")
        );
        let hint = error.client_visible_upstream_error();
        assert_eq!(
            hint.and_then(|hint| hint.code()),
            visible.then_some("unsupported_tool_schema")
        );
        if let Some(hint) = hint {
            assert!(!hint.message().contains("private fixture text"));
            assert!(!hint.message().contains(location));
        }
    }
}

#[tokio::test]
async fn bare_generic_429_classification_enforces_complete_body_and_header_guards() {
    use crate::transport::GenerateMode;
    use gateway_core::error::ProviderErrorKind;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const BARE_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;

    let server = MockServer::start().await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();

    // 1. Exact bare 429 HTTP response -> retry prohibited
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(429).set_body_raw(BARE_BODY, "application/json"))
        .mount(&server)
        .await;
    let bare = client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Json,
            &[],
        )
        .await
        .err()
        .unwrap();
    assert_eq!(bare.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(bare.upstream_status(), Some(429));
    assert!(bare.retry_is_prohibited());

    // 2. HTTP 429 with invalid Retry-After header -> conservative unclassified (not retry_prohibited)
    server.reset().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "not-a-valid-delay")
                .set_body_raw(BARE_BODY, "application/json"),
        )
        .mount(&server)
        .await;
    let invalid_hdr = client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Json,
            &[],
        )
        .await
        .err()
        .unwrap();
    assert_eq!(invalid_hdr.kind(), ProviderErrorKind::RateLimited);
    assert!(!invalid_hdr.retry_is_prohibited());

    // 3. HTTP 200 stream with valid Retry-After header + in-stream exact bare 429 -> unclassified
    server.reset().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("retry-after", "10")
                .set_body_raw(format!("data: {BARE_BODY}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Stream,
            &[],
        )
        .await
        .unwrap();
    let stream_err = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("fixture-model").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .find_map(Result::err)
    .unwrap();
    assert_eq!(stream_err.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(
        stream_err.retry_after(),
        Some(std::time::Duration::from_secs(10))
    );
    assert!(!stream_err.retry_is_prohibited());

    // 4. HTTP 200 stream with invalid Retry-After header + in-stream exact bare 429 -> unclassified
    server.reset().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("retry-after", "invalid-hdr")
                .set_body_raw(format!("data: {BARE_BODY}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Stream,
            &[],
        )
        .await
        .unwrap();
    let stream_err_invalid = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("fixture-model").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .find_map(Result::err)
    .unwrap();
    assert_eq!(stream_err_invalid.kind(), ProviderErrorKind::RateLimited);
    assert!(!stream_err_invalid.retry_is_prohibited());

    // 5. HTTP 429 with exact JSON bytes but incomplete HTTP body (premature disconnect) -> unclassified
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
        // Declare Content-Length larger than actual bytes sent, then drop socket
        let declared = BARE_BODY.len() + 64;
        let raw = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n{BARE_BODY}"
        );
        let _ = sock.write_all(raw.as_bytes()).await;
        let _ = sock.shutdown().await;
    });
    let partial_client =
        CloudCodeClient::new(&format!("http://{addr}").parse().unwrap(), None, &profile).unwrap();
    let partial_err = partial_client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Json,
            &[],
        )
        .await
        .err()
        .unwrap();
    let _ = handle.await;
    assert_eq!(partial_err.kind(), ProviderErrorKind::RateLimited);
    assert!(!partial_err.retry_is_prohibited());
}

#[tokio::test]
async fn bare_generic_429_rejects_extra_envelope_fields_and_non_200_streams() {
    use crate::transport::GenerateMode;
    use gateway_core::error::ProviderErrorKind;

    const BARE_BODY: &str = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;

    let server = MockServer::start().await;
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();

    // 1. 顶层额外字段（含 null）的 429 -> 非纯 429 信封，retry 不被禁止
    for extra in [
        r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"},"extra":null}"#,
        r#"{"response":{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}},"extra":null}"#,
    ] {
        server.reset().await;
        Mock::given(path("/v1internal:generateContent"))
            .respond_with(ResponseTemplate::new(429).set_body_raw(extra, "application/json"))
            .mount(&server)
            .await;
        let error = client
            .generate(
                "proj",
                "fixture-model",
                "tok",
                br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
                GenerateMode::Json,
                &[],
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.upstream_status(), Some(429));
        assert!(
            !error.retry_is_prohibited(),
            "extra envelope field must not be a bare generic 429"
        );
    }

    // 2. 非流式 HTTP 200 内嵌裸 429 -> retry 不被禁止（门控为 stream && 200）
    server.reset().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(BARE_BODY, "application/json"))
        .mount(&server)
        .await;
    let resp = client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Json,
            &[],
        )
        .await
        .unwrap();
    let nonstream_err = transport::events(
        resp,
        transport::ResponseContext {
            stream: false,
            model: UpstreamModelId::new("fixture-model").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .find_map(Result::err)
    .unwrap();
    assert_eq!(nonstream_err.kind(), ProviderErrorKind::RateLimited);
    assert!(!nonstream_err.retry_is_prohibited());

    // 3. 流式 HTTP 206 内嵌裸 429 -> retry 不被禁止（状态码非 200）
    server.reset().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(
            ResponseTemplate::new(206)
                .set_body_raw(format!("data: {BARE_BODY}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = client
        .generate(
            "proj",
            "fixture-model",
            "tok",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            GenerateMode::Stream,
            &[],
        )
        .await
        .unwrap();
    let stream_206_err = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("fixture-model").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .find_map(Result::err)
    .unwrap();
    assert_eq!(stream_206_err.kind(), ProviderErrorKind::RateLimited);
    assert!(!stream_206_err.retry_is_prohibited());
}

#[tokio::test]
async fn stream_prelude_buffers_pure_placeholders_and_classifies_placeholder_only_eof() {
    use gateway_core::error::{ProviderDiagnostic, ProviderErrorKind};

    let server = MockServer::start().await;
    // 1. Pure usageMetadata + empty thought placeholder followed by EOF -> zero client events, placeholder_only_eof
    let p1 = json!({"response":{"responseId":"r-empty","modelVersion":"gemini-4-hydrogen-medium","usageMetadata":{"promptTokenCount":49982,"cachedContentTokenCount":30399,"totalTokenCount":49982}}});
    let p2 = json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"","thought":true}]}}]}});
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {p1}\n\ndata: {p2}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let items = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await;
    assert!(
        items
            .iter()
            .filter_map(|item| item.as_ref().ok())
            .all(|event| !event.has_client_event()),
        "placeholder-only stream must not emit client-deliverable events before EOF"
    );
    let obs = items
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .find_map(|event| event.response_observation())
        .expect("internal HTTP 200 observation must still be recorded");
    assert_eq!(obs.status_code(), Some(200));
    let err = items.into_iter().find_map(Result::err).unwrap();
    assert_eq!(err.kind(), ProviderErrorKind::Protocol);
    assert!(err.retry_is_prohibited());
    assert!(!err.replay_is_safe());
    assert_eq!(
        err.diagnostic().and_then(ProviderDiagnostic::code),
        Some("placeholder_only_eof")
    );

    // 2. Placeholder frames (including empty-text thoughtSignature) followed by real text + STOP -> preserves exact frame order
    server.reset().await;
    let sig_frame = json!({"response":{"responseId":"r-ok","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"","thoughtSignature":"sig-order-1"}]}}]}});
    let body_frame = json!({"response":{"responseId":"r-ok","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"hello world"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":2,"totalTokenCount":14}}});
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {p1}\n\ndata: {sig_frame}\n\ndata: {body_frame}\n\n"),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let ok_events = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let mut validator = EventSequenceValidator::default();
    for event in &ok_events {
        for fact in event.canonical_facts() {
            validator.observe(fact).unwrap();
        }
    }
    validator.finish().unwrap();
    let wires = ok_events
        .iter()
        .filter_map(|e| e.wire_event())
        .map(|w| w.data().clone())
        .collect::<Vec<_>>();
    assert_eq!(wires.len(), 3);
    assert_eq!(
        wires[1]
            .pointer("/candidates/0/content/parts/0/thoughtSignature")
            .and_then(|v| v.as_str()),
        Some("sig-order-1")
    );
    assert_eq!(
        wires[2]
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(|v| v.as_str()),
        Some("hello world")
    );

    // 3. Explicit safety block in HTTP 200 stream is delivered immediately as ContentFilter, NOT treated as placeholder EOF
    server.reset().await;
    let blocked = json!({"response":{"promptFeedback":{"blockReason":"SAFETY"},"usageMetadata":{"promptTokenCount":8}}});
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {blocked}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let blocked_events = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    assert!(blocked_events.iter().any(|e| e.wire_event().is_some()));
    assert!(blocked_events.iter().flat_map(|e| e.canonical_facts()).any(|f| {
        matches!(
            f,
            GatewayEvent::Completed(meta)
                if meta.finish_reason() == Some(gateway_core::event::FinishReason::ContentFilter)
        )
    }));

    // 4. Default BLOCK_REASON_UNSPECIFIED without content + EOF -> placeholder_only_eof (not falsely treated as blocked completion)
    server.reset().await;
    let unspec = json!({"response":{"promptFeedback":{"blockReason":"BLOCK_REASON_UNSPECIFIED"},"usageMetadata":{"promptTokenCount":8}}});
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {unspec}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let unspec_items = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await;
    let unspec_err = unspec_items.into_iter().find_map(Result::err).unwrap();
    assert_eq!(
        unspec_err.diagnostic().and_then(ProviderDiagnostic::code),
        Some("placeholder_only_eof")
    );

    // 5. Placeholder followed by in-stream error object -> discards uncommitted placeholder wire and surfaces exact upstream error
    server.reset().await;
    let in_stream_429 = r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {p1}\n\ndata: {in_stream_429}\n\n"),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let err_items = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await;
    assert!(
        err_items
            .iter()
            .filter_map(|i| i.as_ref().ok())
            .all(|e| !e.has_client_event())
    );
    let surfaced = err_items.into_iter().find_map(Result::err).unwrap();
    assert_eq!(surfaced.kind(), ProviderErrorKind::RateLimited);
    assert!(surfaced.retry_is_prohibited());

    // 6. Candidate-level groundingMetadata without parts is NOT buffered as placeholder
    server.reset().await;
    let grounding_only = json!({"response":{"candidates":[{"index":0,"groundingMetadata":{"webSearchQueries":["rust"]}}]}});
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {grounding_only}\n\n"), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let grounding_items = transport::events(
        resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .collect::<Vec<_>>()
    .await;
    assert!(
        grounding_items
            .iter()
            .filter_map(|i| i.as_ref().ok())
            .any(|e| e.has_client_event()),
        "candidate grounding metadata must release immediately"
    );
    let grounding_err = grounding_items.into_iter().find_map(Result::err).unwrap();
    assert_eq!(grounding_err.kind(), ProviderErrorKind::Protocol);
    assert_eq!(
        grounding_err
            .diagnostic()
            .and_then(ProviderDiagnostic::code),
        None
    );

    // 7. Prelude hold timeout flushes buffered placeholder and still completes stream when content arrives later
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let p1_sse = format!("data: {p1}\n\n");
    let body_sse = format!("data: {body_frame}\n\n");
    let server_task = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 2048];
        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf).await;
        sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .unwrap();
        sock.write_all(format!("{:X}\r\n{}\r\n", p1_sse.len(), p1_sse).as_bytes())
            .await
            .unwrap();
        sock.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        sock.write_all(format!("{:X}\r\n{}\r\n0\r\n\r\n", body_sse.len(), body_sse).as_bytes())
            .await
            .unwrap();
        let _ = sock.shutdown().await;
    });
    let slow_resp = reqwest::get(format!("http://{addr}")).await.unwrap();
    let slow_events = transport::response::events_with_prelude_hold_limit(
        slow_resp,
        transport::ResponseContext {
            stream: true,
            model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
        std::time::Duration::from_millis(25),
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    server_task.await.unwrap();
    assert_eq!(
        slow_events
            .iter()
            .filter(|e| e.wire_event().is_some())
            .count(),
        2
    );
}

#[tokio::test]
async fn five_layer_unknown_null_keys_release_instead_of_being_treated_as_pure_placeholder() {
    use gateway_core::error::{ProviderDiagnostic, ProviderErrorKind};

    let server = MockServer::start().await;
    // 五层各自注入未知 null 键：root / promptFeedback / candidate / content / part
    let bodies = [
        (
            "root.extra",
            json!({"response":{"responseId":"r","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":""}]}}],"extra":null}}),
        ),
        (
            "promptFeedback.extra",
            json!({"response":{"promptFeedback":{"blockReason":"","extra":null}}}),
        ),
        (
            "candidate.extra",
            json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":""}]},"extra":null}]}}),
        ),
        (
            "content.extra",
            json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":""}],"extra":null}}]}}),
        ),
        (
            "part.extra",
            json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"","extra":null}]}}]}}),
        ),
    ];

    for (label, frame) in bodies {
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(format!("data: {frame}\n\n"), "text/event-stream"),
            )
            .mount(&server)
            .await;
        let resp = reqwest::get(server.uri()).await.unwrap();
        let items = transport::events(
            resp,
            transport::ResponseContext {
                stream: true,
                model: UpstreamModelId::new("gemini-4-hydrogen-medium").unwrap(),
                deadline: Deadline::default(),
                cancel: CancellationToken::new(),
                token: "tok".into(),
                pricing: None,
                started_at: std::time::Instant::now(),
            },
        )
        .collect::<Vec<_>>()
        .await;
        // 未知 null 键必须先按白名单键名拒绝纯占位判定 -> 帧被交付而非被当作纯占位前导丢弃
        let delivered = items
            .iter()
            .filter_map(|item| item.as_ref().ok())
            .any(|event| event.wire_event().is_some());
        assert!(
            delivered,
            "{label}: frame with unknown null key must be released, not held as placeholder"
        );
        // 且不得归类为 placeholder_only_eof
        if let Some(err) = items.into_iter().find_map(Result::err) {
            assert!(
                err.diagnostic().and_then(ProviderDiagnostic::code) != Some("placeholder_only_eof"),
                "{label}: unknown null key must not collapse to placeholder_only_eof"
            );
            // 交付后因无 finishReason 的不完整流仍属协议错误
            assert_eq!(err.kind(), ProviderErrorKind::Protocol);
        }
    }
}

#[tokio::test]
async fn aggregated_sse_preserves_distinct_signed_thoughts_usage_fields_and_blocked_feedback() {
    let server = MockServer::start().await;
    let sse_signed = [
        json!({"response":{"responseId":"r-sig","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"step1","thought":true,"thoughtSignature":"sig-a"}]}}],"usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":4}}}),
        json!({"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"step2","thought":true,"thoughtSignature":"sig-b"},{"text":"final"}]},"finishReason":"STOP"}],"promptFeedback":null,"usageMetadata":{"candidatesTokenCount":5,"totalTokenCount":17}}}),
    ]
    .iter()
    .map(|f| format!("data: {f}\n\n"))
    .collect::<String>();
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_signed, "text/event-stream"))
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let events = transport::events_from_upstream(
        resp,
        transport::ResponseContext {
            stream: false,
            model: UpstreamModelId::new("claude-opus-4-6-thinking").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
        true,
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let mut validator = EventSequenceValidator::default();
    for fact in events.iter().flat_map(|event| event.canonical_facts()) {
        validator.observe(fact).unwrap();
    }
    validator.finish().unwrap();
    let wire = events
        .iter()
        .find_map(|event| event.wire_event())
        .unwrap()
        .raw_json_body()
        .unwrap();
    let merged: serde_json::Value = serde_json::from_slice(wire).unwrap();
    let parts = merged["candidates"][0]["content"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0]["thoughtSignature"], "sig-a");
    assert_eq!(parts[1]["thoughtSignature"], "sig-b");
    assert_eq!(parts[2]["text"], "final");
    assert_eq!(merged["usageMetadata"]["promptTokenCount"], 12);
    assert_eq!(merged["usageMetadata"]["cachedContentTokenCount"], 4);
    assert_eq!(merged["usageMetadata"]["candidatesTokenCount"], 5);

    server.reset().await;
    let sse_blocked = [
        json!({"response":{"responseId":"r-blk","promptFeedback":{"blockReason":"SAFETY"}}}),
        json!({"response":{"promptFeedback":null,"usageMetadata":{"promptTokenCount":9}}}),
    ]
    .iter()
    .map(|f| format!("data: {f}\n\n"))
    .collect::<String>();
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse_blocked, "text/event-stream"))
        .mount(&server)
        .await;
    let resp = reqwest::get(server.uri()).await.unwrap();
    let blocked_events = transport::events_from_upstream(
        resp,
        transport::ResponseContext {
            stream: false,
            model: UpstreamModelId::new("gemini-4-hydrogen").unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "tok".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
        true,
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let blocked_wire = blocked_events
        .iter()
        .find_map(|event| event.wire_event())
        .unwrap()
        .raw_json_body()
        .unwrap();
    let blocked_json: serde_json::Value = serde_json::from_slice(blocked_wire).unwrap();
    assert_eq!(blocked_json["promptFeedback"]["blockReason"], "SAFETY");
    assert!(blocked_events.iter().flat_map(|e| e.canonical_facts()).any(|f| {
        matches!(
            f,
            GatewayEvent::Completed(meta)
                if meta.finish_reason() == Some(gateway_core::event::FinishReason::ContentFilter)
        )
    }));
}
