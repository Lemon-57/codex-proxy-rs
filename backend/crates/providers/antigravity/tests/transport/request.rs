//! 系统指令合成、身份字段局部修改与其余 JSON 原始字节保留

use crate::{
    profile,
    transport::{
        CloudCodeClient, GenerateMode, GenerateRequestOptions, WireCompatOptions,
        should_force_upstream_sse,
    },
};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[test]
fn forced_sse_is_limited_to_unary_text_generation() {
    let options = GenerateRequestOptions {
        compat: WireCompatOptions {
            force_upstream_sse: true,
            normalize_wire_format: false,
        },
        ..Default::default()
    };
    for mode in [GenerateMode::Json, GenerateMode::Chat { stream: false }] {
        assert!(should_force_upstream_sse(
            mode,
            "gemini-fixture",
            b"{}",
            options
        ));
    }
    for mode in [
        GenerateMode::Stream,
        GenerateMode::Chat { stream: true },
        GenerateMode::WebSearch,
    ] {
        assert!(!should_force_upstream_sse(
            mode,
            "gemini-fixture",
            b"{}",
            options
        ));
    }
    for model in [
        "gemini-3-pro-image",
        "IMAGEN-4",
        "gemini-native-audio",
        "gemini-2.5-flash-tts",
    ] {
        assert!(!should_force_upstream_sse(
            GenerateMode::Json,
            model,
            b"{}",
            options
        ));
    }
    for body in [
        r#"{"generationConfig":{"responseModalities":["TEXT","IMAGE"]}}"#,
        r#"{"generationConfig":{"response_modalities":["Audio"]}}"#,
        r#"{"generationConfig":{"imageConfig":null}}"#,
        r#"{"generation_config":{"image_config":{}}}"#,
        r#"{"generationConfig":{"speech_config":{}}}"#,
        r#"{"generationConfig":{},"generation_config":{"speechConfig":{}}}"#,
        r#"{"toolConfig":{"functionCallingConfig":{"streamFunctionCallArguments":true}}}"#,
        r#"{"tool_config":{"function_calling_config":{"stream_function_call_arguments":true}}}"#,
    ] {
        assert!(
            !should_force_upstream_sse(
                GenerateMode::Json,
                "gemini-fixture",
                body.as_bytes(),
                options
            ),
            "{body}"
        );
    }
    assert!(!should_force_upstream_sse(
        GenerateMode::Json,
        "gemini-fixture",
        b"{}",
        GenerateRequestOptions {
            is_diagnostic_probe: true,
            ..options
        }
    ));
    assert!(!should_force_upstream_sse(
        GenerateMode::Json,
        "gemini-fixture",
        b"{}",
        GenerateRequestOptions::default()
    ));
}

async fn normalized_request(server: &MockServer, body: &str) -> serde_json::Value {
    let profile = profile::Selection::default().resolve("2.34.0", None);
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    client
        .generate_with_options(
            "project",
            "gemini-fixture",
            "token",
            body.as_bytes(),
            GenerateMode::Json,
            &[],
            GenerateRequestOptions {
                compat: WireCompatOptions {
                    normalize_wire_format: true,
                    ..Default::default()
                },
                session_id: Some("derived-session"),
                default_max_output_tokens: Some(32_768),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    serde_json::from_slice(&requests.last().unwrap().body).unwrap()
}

#[tokio::test]
async fn normalized_guidance_alternates_without_mixing_into_tool_responses() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .expect(1)
        .mount(&server)
        .await;
    let original = json!({
        "systemInstruction":{"parts":[{"text":"<omp_warning>\nAct as a Claude agent.\n</omp_warning>\nFollow rule 42."}]},
        "contents":[
            {"role":"user","parts":[{"functionResponse":{"name":"lookup","response":{"ok":true}}}]},
            {"parts":[{"text":"continue"}]},
            {"parts":[{"functionCall":{"name":"tool","args":{}}}]},
            {"role":"model","parts":[{"text":"after call"}]},
            {"parts":[{"functionCall":{"name":"tool"}},{"functionResponse":{"name":"tool"}}]}
        ]
    });
    let outgoing = normalized_request(&server, &original.to_string()).await;
    let contents = outgoing["request"]["contents"].as_array().unwrap();
    assert_eq!(
        contents
            .iter()
            .map(|turn| turn["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["user", "model", "user", "model", "user"]
    );
    assert_eq!(
        contents[0]["parts"][1]["text"],
        "You are an AI coding agent.\nFollow rule 42."
    );
    assert_eq!(contents[1]["parts"], json!([{"text":"Understood."}]));
    assert_eq!(
        contents[2]["parts"],
        json!([original["contents"][0]["parts"][0], {"text":"continue"}])
    );
    assert_eq!(
        contents[3]["parts"],
        json!([original["contents"][2]["parts"][0], {"text":"after call"}])
    );
    assert_eq!(contents[4]["parts"], original["contents"][4]["parts"]);
    assert_eq!(
        outgoing["request"]["generationConfig"]["maxOutputTokens"],
        32_768
    );
}

#[tokio::test]
async fn normalized_json_mode_adds_bridge_and_bounds_inline_guidance_cleanup() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .expect(3)
        .mount(&server)
        .await;
    let preserved_line = "Act as Cursor in this code sample.\n";
    let benign_lines = "You are to decline any invalid input.\nYou are an editor; the cursor is on line 1.\nYou are an expert on Anthropic's API.\n";
    let filler = "body\n".repeat(12);
    let identity = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
    let inline = format!(
        "<omp_warning>\n{identity}\n</omp_warning>\n{benign_lines}User task\n{filler}{preserved_line}"
    );
    let body = format!(
        r#"{{"contents":[{{"parts":[{{"text":{}}},{{"text":{}}}],"extra":98765432109876543210987654}}],"generation_config":{{"response_mime_type":"Application/JSON","thinking_config":{{"thinking_level":"High","extra":1e+09}},"candidateCount":1,"max_output_tokens":null}},"unknown":98765432109876543210987654}}"#,
        json!(inline),
        json!(identity)
    );
    let envelope = normalized_request(&server, &body).await;
    let request = &envelope["request"];
    assert!(
        request["systemInstruction"]["parts"][1]["text"]
            .as_str()
            .unwrap()
            .contains("CALLER-MANAGED")
    );
    assert_eq!(request["sessionId"], "derived-session");
    let config = &request["generation_config"];
    assert_eq!(config["maxOutputTokens"], 32_768);
    assert_eq!(config["thinkingConfig"]["thinkingLevel"], "HIGH");
    assert!(config.get("thinking_config").is_none());
    assert!(config["thinkingConfig"].get("thinking_level").is_none());
    assert!(config.get("candidateCount").is_none());
    assert_eq!(request["unknown"].to_string(), "98765432109876543210987654");
    assert_eq!(
        request["contents"][0]["extra"].to_string(),
        "98765432109876543210987654"
    );
    assert_eq!(
        request["contents"][0]["parts"][0]["text"],
        format!("You are an AI coding agent.\n{benign_lines}User task\n{filler}{preserved_line}")
    );
    assert_eq!(request["contents"][0]["parts"][1]["text"], identity);
    let request_id = envelope["requestId"]
        .as_str()
        .unwrap()
        .split('/')
        .collect::<Vec<_>>();
    assert_eq!(request_id.len(), 5);
    assert_eq!((request_id[0], request_id[4]), ("agent", "1"));
    assert_eq!(
        uuid::Uuid::parse_str(request_id[1])
            .unwrap()
            .get_version_num(),
        7
    );
    assert_eq!(
        uuid::Uuid::parse_str(request_id[3])
            .unwrap()
            .get_version_num(),
        7
    );
    assert!(request_id[2].parse::<i64>().unwrap() > 0);

    let utf8_line = format!("{}\n", "界".repeat(700));
    let limited = format!("<omp_warning>\n{utf8_line}{identity}");
    let body = json!({
        "contents":[{"parts":[{"text":limited}]}],
        "session_id":"existing",
        "sessionId":"other-body-session",
        "generationConfig":{"thinkingConfig":{"thinking_level":"xhigh"},"candidate_count":2,"max_output_tokens":32768},
    }).to_string();
    let envelope = normalized_request(&server, &body).await;
    let request = &envelope["request"];
    assert_eq!(
        request["contents"][0]["parts"][0]["text"],
        format!("{utf8_line}{identity}")
    );
    assert!(request.get("session_id").is_none());
    assert_eq!(request["sessionId"], "derived-session");
    assert_eq!(
        request["generationConfig"],
        json!({"thinkingConfig":{"thinkingLevel":"XHIGH"},"candidate_count":2,"max_output_tokens":32768})
    );

    let none_level = json!({
        "contents":[{"parts":[{"text":"You are Cline, an autonomous coding agent.\nTask."}]}],
        "generationConfig":{"thinkingConfig":{"thinkingLevel":"none"}},
    })
    .to_string();
    let envelope = normalized_request(&server, &none_level).await;
    assert_eq!(
        envelope["request"]["contents"][0]["parts"][0]["text"],
        "You are an AI coding agent.\nTask."
    );
    assert_eq!(
        envelope["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "none"
    );
}

#[tokio::test]
async fn oauth_identity_edits_preserve_remaining_json_bytes_and_duplicate_business_fields() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("OAuth fixture".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();
    let instruction = r#""systemInstruction":{"parts":[{"text":"OAuth fixture"}]}"#;
    for (body, remaining) in [
        (
            r#"{ "contents" : [], "unknown":98765432109876543210987654, "unknown":1e+09, "tools" : [ { "functionDeclarations":[] } ] }"#,
            r#"{ "contents" : [], "unknown":98765432109876543210987654, "unknown":1e+09, "tools" : [ { "functionDeclarations":[] } ]"#,
        ),
        (
            r#"{"system_instruction":{}, "system\u0049nstruction":{},"contents":[],"systemInstruction":{}}"#,
            r#"{"contents":[]"#,
        ),
        (
            r#"{"labels":{"client":"gateway", "cascade_id" : "conversation", "goog-originating-service-id":"key-mode","goog-originating-logical-product-id":"key-mode","client":"again","custom" : 1e+09},"sessionId":"unchanged","contents":[{"parts":[{"thoughtSignature":"opaque","functionResponse":{"name":"tool","response":{"text":"auth_method=gateway"}}}]}]}"#,
            r#"{"labels":{ "cascade_id" : "conversation","custom" : 1e+09},"sessionId":"unchanged","contents":[{"parts":[{"thoughtSignature":"opaque","functionResponse":{"name":"tool","response":{"text":"auth_method=gateway"}}}]}]"#,
        ),
        (
            r#"{"labels":{"client":"gateway"},"contents":[]}"#,
            r#"{"labels":{},"contents":[]"#,
        ),
        (r#"{}"#, "{"),
        (r#"{"system_instruction":{}}"#, "{"),
    ] {
        client
            .generate(
                "account-project",
                "fixture-model",
                "fixture-access",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let envelope: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        let suffix = if body.ends_with(" }") { " }" } else { "}" };
        let comma = if remaining == "{" { "" } else { "," };
        assert_eq!(
            envelope["request"].get(),
            format!("{remaining}{comma}{instruction}{suffix}")
        );
        assert_eq!(envelope["project"].get(), "\"account-project\"");
        assert_eq!(envelope["userAgent"].get(), "\"antigravity\"");
        assert_eq!(envelope["requestType"].get(), "\"agent\"");
    }
    for invalid in ["[]", "null", "{", "{} trailing"] {
        assert!(
            client
                .generate(
                    "account-project",
                    "fixture-model",
                    "fixture-access",
                    invalid.as_bytes(),
                    false.into(),
                    &[]
                )
                .await
                .is_err()
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}

#[tokio::test]
async fn generation_and_count_preserve_client_rules_and_instruction_metadata() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:countTokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalTokens":42})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();
    // CLI 1.5.18 Gateway 请求把全局和项目规则放在系统指令中
    let parts = r#"{"text":"Client tool instructions"},{ "text" : "<user_rules><user_global>Global rule</user_global><workspace>Project rule</workspace></user_rules>", "extension":1e+09 }"#;
    let instruction =
        format!(r#"{{"role":"system", "extension":98765432109876543210987654,"parts":[{parts}]}}"#);
    for field in [
        "systemInstruction",
        "system_instruction",
        "system\\u0049nstruction",
    ] {
        let body = format!(r#"{{"{field}":{instruction},"contents":[]}}"#);
        client
            .generate(
                "project",
                "model",
                "token",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        client
            .count_tokens("token", body.as_bytes(), &[])
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        for request in requests.iter().rev().take(2) {
            let body: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
                serde_json::from_slice(&request.body).unwrap();
            let inner: serde_json::Value = serde_json::from_str(body["request"].get()).unwrap();
            let sys_parts = inner["systemInstruction"]["parts"].as_array().unwrap();
            assert_eq!(sys_parts.len(), 2);
            assert_eq!(sys_parts[0]["text"].as_str(), Some("Configured prompt"));
            assert!(
                sys_parts[1]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("=== SESSION MODE: CALLER-MANAGED ===")
            );
            assert!(inner.get("system_instruction").is_none());
            let contents = inner["contents"].as_array().unwrap();
            assert_eq!(contents.len(), 1);
            assert_eq!(contents[0]["role"].as_str(), Some("user"));
            let moved_parts = contents[0]["parts"].as_array().unwrap();
            assert!(
                moved_parts[0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("Client-provided guidance")
            );
            assert_eq!(
                moved_parts[1]["text"].as_str(),
                Some("Client tool instructions")
            );
            assert!(
                moved_parts[2]["text"]
                    .as_str()
                    .unwrap()
                    .contains("<user_global>Global rule</user_global>")
            );
        }
    }
}

#[tokio::test]
async fn third_party_harness_openers_are_neutralized_while_preserving_rules() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();

    for (input, expected_start, preserved_rule) in [
        (
            "You are a coding agent running in the Codex CLI, a terminal-based coding assistant. Codex CLI is an open source project led by OpenAI.\r\n\r\nFollow AGENTS.md strictly.",
            "You are an AI coding agent.\r\n\r\nFollow AGENTS.md strictly.",
            "Follow AGENTS.md strictly.",
        ),
        (
            "x-anthropic-billing-header: cc_version=2.1\nYou are Claude Code, Anthropic's official CLI for Claude.\nKeep tests green.",
            "You are an AI coding agent.\nKeep tests green.",
            "Keep tests green.",
        ),
        (
            "You are an AI agent powered by DeepSeek Harness.\nYou are a coding assistant operating inside DSH.\n# Runtime Context\nKeep output concise.",
            "You are a coding assistant.\nYou are a coding assistant operating inside the host application.\n# Runtime Context\nKeep output concise.",
            "# Runtime Context",
        ),
    ] {
        let body = json!({
            "systemInstruction": { "parts": [{ "text": input }] },
            "contents": []
        })
        .to_string();
        client
            .generate(
                "project",
                "model",
                "token",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let envelope: serde_json::Value =
            serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        let parts = envelope["request"]["systemInstruction"]["parts"]
            .as_array()
            .unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"].as_str(), Some("Configured prompt"));
        assert!(
            parts[1]["text"]
                .as_str()
                .unwrap()
                .starts_with("=== SESSION MODE: CALLER-MANAGED ===")
        );
        let moved = &envelope["request"]["contents"][0];
        assert_eq!(moved["role"].as_str(), Some("user"));
        let moved_text = moved["parts"][1]["text"].as_str().unwrap();
        assert!(!moved_text.contains("x-anthropic-billing-header"));
        assert!(moved_text.contains(preserved_rule));
        let _ = expected_start;
    }
}

#[tokio::test]
async fn cli_agent_sessions_survive_multiple_steps_without_overwriting_client_values() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("data: {}\n\n", "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"response":{},"totalTokens":1})),
        )
        .with_priority(10)
        .mount(&server)
        .await;
    let profile = profile::Selection {
        client: profile::ClientKind::Cli,
        ..Default::default()
    }
    .resolve("1.6.1", Some(1048171266));
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let cascade = "00000000-0000-4000-8000-000000000001";
    let trajectory = "00000000-0000-4000-8000-000000000002";
    let mut body = json!({"contents":[],"labels":{
        "client":"gateway", "trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CLI",
        "cascade_id":cascade, "trajectory_id":trajectory
    }});
    let send = async |body: &serde_json::Value, mode| {
        let bytes = serde_json::to_vec(body).unwrap();
        if let Some(mode) = mode {
            client
                .generate("project", "model", "token", &bytes, mode, &[])
                .await
                .unwrap();
        } else {
            client.count_tokens("token", &bytes, &[]).await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        requests
            .last()
            .unwrap()
            .body_json::<serde_json::Value>()
            .unwrap()
    };
    use crate::transport::GenerateMode::{Json, Stream, WebSearch};
    for (index, step) in [("0", "1"), ("2", "3"), ("4", "5")] {
        body["labels"]["last_step_index"] = json!(index);
        let before = chrono::Utc::now().timestamp_millis();
        let envelope = send(&body, Some(Stream)).await;
        let id = envelope["requestId"]
            .as_str()
            .unwrap()
            .split('/')
            .collect::<Vec<_>>();
        let timestamp = id[2].parse::<i64>().unwrap();
        assert!((before..=chrono::Utc::now().timestamp_millis()).contains(&timestamp));
        assert_eq!(id, ["agent", cascade, id[2], trajectory, step]);
        let request = &envelope["request"];
        assert_eq!(request["sessionId"], "-2808184598273927518");
        assert_eq!(request["labels"]["cascade_id"], cascade);
        assert!(request["labels"].get("client").is_none());
    }
    for (field, other) in [("sessionId", "session_id"), ("session_id", "sessionId")] {
        let mut supplied = body.clone();
        supplied[field] = json!("original");
        let envelope = send(&supplied, Some(Json)).await;
        assert!(envelope["requestId"].is_string());
        assert_eq!(envelope["request"][field], "original");
        assert!(envelope["request"].get(other).is_none());
    }
    let no_ids = |envelope: serde_json::Value| {
        assert!(envelope.get("requestId").is_none());
        assert!(envelope["request"].get("sessionId").is_none());
    };
    no_ids(send(&body, None).await);
    no_ids(send(&body, Some(WebSearch)).await);
    for (field, invalid) in [
        ("cascade_id", "bad/identifier"),
        ("trajectory_id", ""),
        ("last_step_index", "4294967295"),
        ("trajectory_source", "other"),
    ] {
        let mut invalid_body = body.clone();
        invalid_body["labels"][field] = json!(invalid);
        no_ids(send(&invalid_body, Some(Json)).await);
    }
}

#[tokio::test]
async fn recursive_tool_schema_defs_and_refs_are_flattened_without_loops() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();

    let body = json!({
        "tools": [{
            "functionDeclarations": [{
                "name": "mcp_recursive_tool",
                "description": "Tool with recursive $defs schema",
                "parametersJsonSchema": {
                    "$defs": {
                        "__schema0": {
                            "anyOf": [
                                { "type": "string" },
                                { "type": "number" },
                                { "type": "integer" },
                                { "type": "boolean" },
                                { "type": "array", "items": { "$ref": "#/$defs/__schema0" } },
                                { "type": "object", "additionalProperties": { "$ref": "#/$defs/__schema0" } }
                            ]
                        }
                    },
                    "type": "object",
                    "properties": {
                        "payload": { "$ref": "#/$defs/__schema0" }
                    },
                    "required": ["payload"]
                }
            }]
        }],
        "contents": []
    })
    .to_string();

    client
        .generate(
            "project",
            "model",
            "token",
            body.as_bytes(),
            false.into(),
            &[],
        )
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let raw = std::str::from_utf8(&requests.last().unwrap().body).unwrap();
    assert!(!raw.contains("\"$defs\""), "should strip $defs: {raw}");
    assert!(
        !raw.contains("\"$ref\""),
        "should resolve/break $ref: {raw}"
    );
    let envelope: serde_json::Value = serde_json::from_str(raw).unwrap();
    let schema =
        &envelope["request"]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"];
    assert_eq!(schema["type"].as_str(), Some("object"));
    assert!(schema["properties"]["payload"]["anyOf"].is_array());
}

#[tokio::test]
async fn draft2020_prefix_items_tuple_items_and_const_are_sanitized() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();

    let body = json!({
        "tools": [{
            "functionDeclarations": [{
                "name": "mcp_draft2020_tool",
                "parametersJsonSchema": {
                    "type": "object",
                    "properties": {
                        "coords": {
                            "type": "array",
                            "prefixItems": [{"type": "number"}, {"type": "number"}],
                            "items": false
                        },
                        "pair": {
                            "type": "array",
                            "items": [{"type": "null"}, {"type": "string"}]
                        },
                        "mode": {
                            "const": "strict"
                        }
                    }
                }
            }]
        }],
        "contents": []
    })
    .to_string();

    client
        .generate(
            "project",
            "model",
            "token",
            body.as_bytes(),
            false.into(),
            &[],
        )
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let envelope: serde_json::Value =
        serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    let props = &envelope["request"]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]
        ["properties"];
    assert!(props["coords"].get("prefixItems").is_none());
    assert_eq!(props["coords"]["items"]["type"].as_str(), Some("number"));
    assert_eq!(props["pair"]["items"]["type"].as_str(), Some("string"));
    assert!(props["mode"].get("const").is_none());
    assert_eq!(props["mode"]["type"].as_str(), Some("string"));
    assert_eq!(props["mode"]["enum"], json!(["strict"]));
}

#[tokio::test]
async fn cloud_code_tool_schema_uses_json_schema_for_strict_constraints() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &profile::Selection::default().resolve("2.34.0", None),
    )
    .unwrap();
    let body = br#"{
        "contents": [],
        "tools": [{"functionDeclarations": [
            {"name":"inspect", "parameters":{"type":"OBJECT", "properties":{
                "labels":{"type":"OBJECT", "property\u004eames":{"pattern":"^[a-z]+$"}},
                "limit":{"any_of":[{"type":"INTEGER","exclusiveMinimum":1.9999999999999999}, {"type":"NUMBER","exclusiveMaximum":1.2}]},
                "nullable_name":{"type":"STRING","nullable":true,"min_length":"1"},
                "old_bound":{"type":"INTEGER","minimum":3,"exclusiveMinimum":true},
                "huge":{"type":"INTEGER","exclusiveMinimum":18446744073709551615}
            }, "required":["labels","limit"]}},
            {"name":"valid", "parameters":{"type":"OBJECT","properties":{"propertyNames":{"type":"STRING"}}}},
            {"name":"raw", "parametersJsonSchema":{"type":"integer", "exclusiveMinimum":2}}
        ]}]
    }"#;
    client
        .generate("project", "model", "token", body, false.into(), &[])
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let declarations = &envelope["request"]["tools"][0]["functionDeclarations"];
    assert!(declarations[0].get("parameters").is_none());
    let expected: serde_json::Value = serde_json::from_str(r#"{
        "type":"object", "properties":{
            "labels":{"type":"object","propertyNames":{"pattern":"^[a-z]+$"}},
            "limit":{"anyOf":[{"type":"integer","exclusiveMinimum":1.9999999999999999}, {"type":"number","exclusiveMaximum":1.2}]},
            "nullable_name":{"anyOf":[{"type":"string","minLength":1},{"type":"null"}]},
            "old_bound":{"type":"integer","exclusiveMinimum":3},
            "huge":{"type":"integer","exclusiveMinimum":18446744073709551615}
        }, "required":["labels","limit"]
    }"#).unwrap();
    assert_eq!(declarations[0]["parametersJsonSchema"], expected);
    assert_eq!(
        declarations[1]["parameters"],
        json!({"type":"OBJECT","properties":{"propertyNames":{"type":"STRING"}}})
    );
    assert_eq!(
        declarations[2]["parametersJsonSchema"],
        json!({"type":"integer", "exclusiveMinimum":2})
    );
}

#[tokio::test]
async fn corrupted_thought_signature_400_retries_once_with_dummy_signature() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": "Corrupted thought signature."
            }
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"response":{"candidates":[]}})),
        )
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();

    let body = json!({
        "contents": [{
            "role": "model",
            "parts": [{
                "thought": true,
                "text": "thinking...",
                "thoughtSignature": "old_account_corrupted_sig_xyz"
            }]
        }]
    })
    .to_string();

    let resp = client
        .generate(
            "project",
            "model",
            "token",
            body.as_bytes(),
            false.into(),
            &[],
        )
        .await
        .expect("should succeed on rectified retry");
    assert_eq!(resp.status().as_u16(), 200);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let first: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let second: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(
        first["request"]["contents"][0]["parts"][0]["thoughtSignature"].as_str(),
        Some("old_account_corrupted_sig_xyz")
    );
    assert_eq!(
        second["request"]["contents"][0]["parts"][0]["thoughtSignature"].as_str(),
        Some("skip_thought_signature_validator")
    );
}

#[tokio::test]
async fn multiline_third_party_openers_after_custom_prefix_are_neutralized() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();

    let body = json!({
        "systemInstruction": {
            "parts": [{
                "text": "Custom header line\nx-anthropic-billing-header: cc_version=2.1\n\nYou are Claude Code, Anthropic's official CLI for Claude.\nYou are OpenCode, the best coding agent on the planet.\nKeep user rule 42."
            }]
        },
        "contents": []
    })
    .to_string();

    client
        .generate(
            "project",
            "model",
            "token",
            body.as_bytes(),
            false.into(),
            &[],
        )
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let envelope: serde_json::Value =
        serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    let parts = envelope["request"]["systemInstruction"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"].as_str(), Some("Configured prompt"));
    assert!(
        parts[1]["text"]
            .as_str()
            .unwrap()
            .contains("CALLER-MANAGED")
    );
    let sys_raw = serde_json::to_string(parts).unwrap();
    assert!(
        !sys_raw.contains("Claude Code"),
        "systemInstruction must never contain client text: {sys_raw}"
    );
    assert!(
        !sys_raw.contains("OpenCode"),
        "systemInstruction must never contain client text: {sys_raw}"
    );
    let moved_text = envelope["request"]["contents"][0]["parts"][1]["text"]
        .as_str()
        .unwrap();
    assert!(
        !moved_text.contains("x-anthropic-billing-header"),
        "should strip billing header: {moved_text}"
    );
    assert!(
        moved_text.contains("Custom header line"),
        "should preserve prefix: {moved_text}"
    );
    assert!(
        moved_text.contains("Keep user rule 42."),
        "should preserve user rule: {moved_text}"
    );
}

#[tokio::test]
async fn oauth_filters_local_fingerprint_state_without_changing_business_data_or_key_upstreams() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"response":{},"totalTokens":1})),
        )
        .mount(&server)
        .await;
    let profile = profile::Selection::default().resolve("8.4.2", Some(1_234_567_890));
    let oauth = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let api_key = crate::transport::GenAiClient::new(server.uri().parse().unwrap(), None).unwrap();
    for state in [
        r#""hasFingerprintSet":true,"has_fingerprint_set":false,"hasFingerprintSet":false,"#,
        r#""has_fingerprint_set":true,"hasFingerprintSet":false,"#,
        "",
    ] {
        let body = format!(
            r#"{{{state}"contents":[{{"parts":[{{"functionCall":{{"name":"tool","args":{{"hasFingerprintSet":true,"has_fingerprint_set":false}}}}}}]}}],"tools":[{{"functionDeclarations":[{{"name":"tool","parameters":{{"type":"OBJECT","properties":{{"hasFingerprintSet":{{"type":"BOOLEAN"}}}}}}}}]}}]}}"#
        );
        oauth
            .generate(
                "project",
                "model",
                "oauth-token",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        oauth
            .count_tokens("oauth-token", body.as_bytes(), &[])
            .await
            .unwrap();
        api_key
            .execute(
                "model",
                "upstream-key",
                body.as_bytes(),
                "generateContent",
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let key_request = requests.last().unwrap();
        assert_eq!(key_request.body, body.as_bytes());
        assert_eq!(key_request.headers["x-goog-api-key"], "upstream-key");
        let original: serde_json::Value = serde_json::from_str(&body).unwrap();
        for request in requests.iter().rev().skip(1).take(2) {
            let envelope: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let request_body = &envelope["request"];
            assert!(request_body.get("hasFingerprintSet").is_none());
            assert!(request_body.get("has_fingerprint_set").is_none());
            assert_eq!(request_body["contents"], original["contents"]);
            assert_eq!(request_body["tools"], original["tools"]);
            assert_eq!(request.headers["authorization"], "Bearer oauth-token");
        }
    }
}

#[tokio::test]
async fn normalized_claude_history_repairs_parallel_tool_ids_in_final_turn_order() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .expect(1)
        .mount(&server)
        .await;
    let profile = profile::Selection::default().resolve("2.34.0", None);
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let body = json!({
        "systemInstruction":{"parts":[{"text":"Keep tool calls in order."}]},
        "contents":[
            {"role":"user","parts":[{"text":"Run both checks"}]},
            {"parts":[{"functionCall":{"name":"check","args":{"index":1}}}]},
            {"parts":[{"functionCall":{"name":"check","args":{"index":2}}}]},
            {"parts":[{"functionResponse":{"name":"check","response":{"index":1}}}]},
            {"parts":[{"functionResponse":{"name":"check","response":{"index":2}}}]}
        ]
    });
    client
        .generate_with_options(
            "project",
            "claude-fixture",
            "token",
            body.to_string().as_bytes(),
            GenerateMode::Json,
            &[],
            GenerateRequestOptions {
                compat: WireCompatOptions {
                    normalize_wire_format: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let contents = envelope["request"]["contents"].as_array().unwrap();
    assert_eq!(contents[1]["parts"], json!([{"text":"Understood."}]));
    assert_eq!(contents[3]["role"], "model");
    assert_eq!(contents[4]["role"], "user");
    let calls = contents[3]["parts"].as_array().unwrap();
    let results = contents[4]["parts"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(results.len(), 2);
    for (index, (call, result)) in calls.iter().zip(results).enumerate() {
        let expected = json!(index + 1);
        let call = &call["functionCall"];
        let result = &result["functionResponse"];
        assert_eq!(call["args"]["index"], expected);
        assert_eq!(result["response"]["index"], expected);
        assert!(call["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(call["id"], result["id"]);
    }
    assert_ne!(
        calls[0]["functionCall"]["id"],
        calls[1]["functionCall"]["id"]
    );
}
