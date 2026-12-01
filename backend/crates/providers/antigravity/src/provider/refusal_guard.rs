//! Antigravity 内容级 429 拒绝护栏与严格脱敏结构诊断

use std::{
    collections::BTreeMap,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub(crate) const REFUSAL_GUARD_LADDER_SECS: [u64; 3] = [30, 120, 300];
pub(crate) const REFUSAL_GUARD_PROBE_LEASE: Duration = Duration::from_secs(45);
pub(crate) const REFUSAL_GUARD_MAX_TOTAL: usize = 4096;
pub(crate) const REFUSAL_GUARD_MAX_PER_TENANT: usize = 128;
pub(crate) const REFUSAL_DIAG_MAX_ENTRIES: usize = 512;
pub(crate) const REFUSAL_DIAG_TTL: Duration = Duration::from_secs(6 * 3600);
pub(crate) const REWRITE_PROFILE_VERSION: &str = "agy-sysuser-v1";

pub(crate) const fn rewrite_profile_version(
    compat: crate::transport::WireCompatOptions,
) -> &'static str {
    match (compat.force_upstream_sse, compat.normalize_wire_format) {
        (false, false) => REWRITE_PROFILE_VERSION,
        (true, false) => "agy-sysuser-v2-sse",
        (false, true) => "agy-sysuser-v2-compat",
        (true, true) => "agy-sysuser-v2-sse-compat",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefusalGuardPolicy {
    pub shadow_enabled: bool,
    pub enforce_enabled: bool,
}

impl Default for RefusalGuardPolicy {
    /// 与未设置环境变量时一致：影子开启、强制关闭
    fn default() -> Self {
        Self {
            shadow_enabled: true,
            enforce_enabled: false,
        }
    }
}

impl RefusalGuardPolicy {
    pub(crate) fn from_env() -> Self {
        let parse_bool = |name: &str, default: bool| -> bool {
            std::env::var(name)
                .ok()
                .map(|raw| {
                    let lower = raw.trim().to_ascii_lowercase();
                    matches!(lower.as_str(), "1" | "true" | "yes" | "on")
                })
                .unwrap_or(default)
        };
        Self {
            shadow_enabled: parse_bool("CPR_AGY_REFUSAL_GUARD_SHADOW", true),
            enforce_enabled: parse_bool("CPR_AGY_REFUSAL_GUARD_ENFORCE", false),
        }
    }
}

fn process_hmac_secret() -> &'static [u8; 32] {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    SECRET.get_or_init(|| {
        if let Ok(raw) = std::env::var("CPR_AGY_REFUSAL_GUARD_HMAC_KEY")
            && !raw.trim().is_empty()
        {
            let digest = Sha256::digest(raw.trim().as_bytes());
            let mut key = [0u8; 32];
            key.copy_from_slice(&digest);
            return key;
        }
        let mut key = [0u8; 32];
        if getrandom::fill(&mut key).is_err() {
            let digest = Sha256::digest(b"cpr-agy-refusal-guard-fallback-key");
            key.copy_from_slice(&digest);
        }
        key
    })
}

pub(crate) fn keyed_hmac_hex(domain: &str, input: &[u8]) -> String {
    let key = process_hmac_secret();
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (index, byte) in key.iter().enumerate() {
        ipad[index] ^= byte;
        opad[index] ^= byte;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(domain.as_bytes());
    inner.update([0]);
    inner.update(input);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    hex::encode(outer.finalize())
}

/// 规范化语义请求体：剔除请求级随机/会话易变键后做有序键序列化
pub(crate) fn canonicalize_semantic_body(raw_body: &[u8]) -> Vec<u8> {
    let Ok(value) = serde_json::from_slice::<Value>(raw_body) else {
        return raw_body.to_vec();
    };
    let stripped = strip_volatile_fields(&value, 0);
    serde_json::to_vec(&stripped).unwrap_or_else(|_| raw_body.to_vec())
}

fn strip_volatile_fields(value: &Value, depth: usize) -> Value {
    if depth > 48 {
        return value.clone();
    }
    match value {
        Value::Object(map) => {
            let mut sorted = Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                if matches!(
                    key.as_str(),
                    "requestId"
                        | "request_id"
                        | "traceId"
                        | "trace_id"
                        | "sessionId"
                        | "session_id"
                        | "clientRequestId"
                        | "client_request_id"
                        | "timestamp"
                        | "createdAt"
                ) {
                    continue;
                }
                if let Some(child) = map.get(key) {
                    sorted.insert(key.clone(), strip_volatile_fields(child, depth + 1));
                }
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| strip_volatile_fields(item, depth + 1))
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GuardKeyMaterial {
    pub tenant_hash: String,
    pub content_hmac: String,
}

pub(crate) fn build_guard_key(
    trusted_tenant: &str,
    pool: &str,
    final_model: &str,
    operation: &str,
    rewrite_version: &str,
    raw_body: &[u8],
) -> GuardKeyMaterial {
    let tenant_hash = keyed_hmac_hex("agy-tenant/v1", trusted_tenant.as_bytes());
    let canonical_body = canonicalize_semantic_body(raw_body);
    let mut combined = Vec::with_capacity(
        trusted_tenant.len()
            + pool.len()
            + final_model.len()
            + operation.len()
            + rewrite_version.len()
            + canonical_body.len()
            + 16,
    );
    for part in [
        trusted_tenant.as_bytes(),
        pool.as_bytes(),
        final_model.as_bytes(),
        operation.as_bytes(),
        rewrite_version.as_bytes(),
        canonical_body.as_slice(),
    ] {
        combined.extend_from_slice(part);
        combined.push(0x1f);
    }
    let content_hmac = keyed_hmac_hex("agy-refusal-guard/v1", &combined);
    GuardKeyMaterial {
        tenant_hash: tenant_hash[..24.min(tenant_hash.len())].to_owned(),
        content_hmac,
    }
}

/// 从入站已是原生 GenAI 的生成请求中提取护栏键所需的最小输入
pub(crate) struct GuardInputs {
    stream: bool,
    trusted_tenant: Option<String>,
    body: bytes::Bytes,
}

impl GuardInputs {
    /// 仅接受 `Operation::Generate` 且协议为原生 GenAI 的请求；其他情况交由选号后的二次检查
    pub(crate) fn from_operation(operation: &gateway_core::operation::Operation) -> Option<Self> {
        let gateway_core::operation::Operation::Generate(generate) = operation else {
            return None;
        };
        let payload = generate.protocol_payload();
        if payload.protocol() != gateway_protocol::genai::GENAI_PROTOCOL {
            return None;
        }
        let context = payload.context();
        let stream = context
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let trusted_tenant = context
            .get("trusted_tenant_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
        let body = operation.middleware_body().ok()?;
        Some(Self {
            stream,
            trusted_tenant,
            body,
        })
    }

    /// 与选号后终端路径完全一致的键推导（租户回退客户端 Key 引用、操作名随流式标志）
    pub(crate) fn key_with_version(
        &self,
        client_key_ref: &str,
        pool: &str,
        final_model: &str,
        rewrite_version: &str,
    ) -> GuardKeyMaterial {
        let tenant_scope = self.trusted_tenant.as_deref().unwrap_or(client_key_ref);
        let operation = if self.stream {
            "streamGenerateContent"
        } else {
            "generateContent"
        };
        build_guard_key(
            tenant_scope,
            pool,
            final_model,
            operation,
            rewrite_version,
            &self.body,
        )
    }
}

/// 选号前已完成的护栏判定；正文未被改写时由终端沿用，避免重复抢占单飞探针
#[derive(Debug, Clone)]
pub(crate) struct PreSelectionGuard {
    pub key: GuardKeyMaterial,
    pub probe_generation: Option<u64>,
}

impl PreSelectionGuard {
    pub(crate) fn matches(&self, key: &GuardKeyMaterial) -> bool {
        self.key.tenant_hash == key.tenant_hash && self.key.content_hmac == key.content_hmac
    }
}

fn size_bucket(bytes: usize) -> &'static str {
    match bytes {
        0..=4096 => "0-4k",
        4097..=16384 => "4k-16k",
        16385..=65536 => "16k-64k",
        65537..=131072 => "64k-128k",
        131073..=524288 => "128k-512k",
        _ => "512k+",
    }
}

const DETECTOR_NEEDLES: [(&str, &str); 4] = [
    ("claude_code", "claude code"),
    ("codex_cli", "codex cli"),
    ("opencode", "opencode"),
    ("billing_header", "x-anthropic-billing-header"),
];
const MAX_DETECTOR_HITS: usize = 16;

fn scan_detector_hits(text: &str, location: &str, hits: &mut Vec<String>) {
    let lower = text.to_ascii_lowercase();
    for (id, needle) in DETECTOR_NEEDLES {
        if lower.contains(needle) && hits.len() < MAX_DETECTOR_HITS {
            hits.push(format!("{id}:{location}"));
        }
    }
}

fn first_field<'a>(object: &'a Map<String, Value>, names: &[&str]) -> Option<&'a Value> {
    names
        .iter()
        .find_map(|name| object.get(*name).filter(|value| !value.is_null()))
}

fn value_is_non_empty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        // Content 对象以 parts 为准：{"parts": []} 视为空
        Value::Object(map) => map.get("parts").map_or(!map.is_empty(), value_is_non_empty),
        _ => true,
    }
}

/// 仅允许闭集白名单值，确保零客户端控制明文进入 diag_ring
fn normalize_role_bucket(role: &str) -> &'static str {
    if role.eq_ignore_ascii_case("user") {
        "user"
    } else if role.eq_ignore_ascii_case("model") {
        "model"
    } else if role.eq_ignore_ascii_case("system") {
        "system"
    } else if role.eq_ignore_ascii_case("function") {
        "function"
    } else if role.eq_ignore_ascii_case("tool") {
        "tool"
    } else {
        "other"
    }
}

fn normalize_part_key(key: &str) -> &'static str {
    match key {
        "text" => "text",
        "inlineData" => "inlineData",
        "inline_data" => "inline_data",
        "fileData" => "fileData",
        "file_data" => "file_data",
        "functionCall" => "functionCall",
        "function_call" => "function_call",
        "functionResponse" => "functionResponse",
        "function_response" => "function_response",
        "thought" => "thought",
        "thoughtSignature" => "thoughtSignature",
        "thought_signature" => "thought_signature",
        "executableCode" => "executableCode",
        "executable_code" => "executable_code",
        "codeExecutionResult" => "codeExecutionResult",
        "code_execution_result" => "code_execution_result",
        "videoMetadata" => "videoMetadata",
        "video_metadata" => "video_metadata",
        _ => "other",
    }
}

fn normalize_generation_config_key(key: &str) -> &'static str {
    match key {
        "stopSequences" => "stopSequences",
        "stop_sequences" => "stop_sequences",
        "responseMimeType" => "responseMimeType",
        "response_mime_type" => "response_mime_type",
        "responseSchema" => "responseSchema",
        "response_schema" => "response_schema",
        "responseJsonSchema" => "responseJsonSchema",
        "response_json_schema" => "response_json_schema",
        "responseModalities" => "responseModalities",
        "response_modalities" => "response_modalities",
        "candidateCount" => "candidateCount",
        "candidate_count" => "candidate_count",
        "maxOutputTokens" => "maxOutputTokens",
        "max_output_tokens" => "max_output_tokens",
        "temperature" => "temperature",
        "topP" => "topP",
        "top_p" => "top_p",
        "topK" => "topK",
        "top_k" => "top_k",
        "presencePenalty" => "presencePenalty",
        "presence_penalty" => "presence_penalty",
        "frequencyPenalty" => "frequencyPenalty",
        "frequency_penalty" => "frequency_penalty",
        "responseLogprobs" => "responseLogprobs",
        "response_logprobs" => "response_logprobs",
        "logprobs" => "logprobs",
        "enableEnhancedCivicAnswers" => "enableEnhancedCivicAnswers",
        "enable_enhanced_civic_answers" => "enable_enhanced_civic_answers",
        "speechConfig" => "speechConfig",
        "speech_config" => "speech_config",
        "thinkingConfig" => "thinkingConfig",
        "thinking_config" => "thinking_config",
        "imageConfig" => "imageConfig",
        "image_config" => "image_config",
        "mediaResolution" => "mediaResolution",
        "media_resolution" => "media_resolution",
        "seed" => "seed",
        "audioTimestamp" => "audioTimestamp",
        "audio_timestamp" => "audio_timestamp",
        "routingConfig" => "routingConfig",
        "routing_config" => "routing_config",
        "modelSelectionConfig" => "modelSelectionConfig",
        "model_selection_config" => "model_selection_config",
        _ => "_unknown",
    }
}

fn normalize_thinking_level(level: &str) -> Option<&'static str> {
    if level.eq_ignore_ascii_case("minimal") {
        Some("minimal")
    } else if level.eq_ignore_ascii_case("low") {
        Some("low")
    } else if level.eq_ignore_ascii_case("medium") {
        Some("medium")
    } else if level.eq_ignore_ascii_case("high") {
        Some("high")
    } else if level.eq_ignore_ascii_case("xhigh") {
        Some("xhigh")
    } else if level.eq_ignore_ascii_case("none") {
        Some("none")
    } else if level.eq_ignore_ascii_case("thinking_level_unspecified") {
        Some("thinking_level_unspecified")
    } else {
        None
    }
}

fn normalize_response_mime_type(mime: &str) -> Option<&'static str> {
    if mime.eq_ignore_ascii_case("text/plain") {
        Some("text/plain")
    } else if mime.eq_ignore_ascii_case("application/json") {
        Some("application/json")
    } else if mime.eq_ignore_ascii_case("text/x.enum") {
        Some("text/x.enum")
    } else if mime.eq_ignore_ascii_case("application/xml") {
        Some("application/xml")
    } else if mime.eq_ignore_ascii_case("text/markdown") {
        Some("text/markdown")
    } else if mime.eq_ignore_ascii_case("text/csv") {
        Some("text/csv")
    } else if mime.eq_ignore_ascii_case("text/html") {
        Some("text/html")
    } else {
        None
    }
}

/// systemInstruction 的结构事实：是否存在、序列化大小与关键词命中位置（零明文）
fn scan_system_instruction(root: &Map<String, Value>, hits: &mut Vec<String>) -> (bool, usize) {
    let Some(system) = first_field(root, &["systemInstruction", "system_instruction"]) else {
        return (false, 0);
    };
    if !value_is_non_empty(system) {
        return (false, 0);
    }
    let bytes = serde_json::to_vec(system).map_or(0, |bytes| bytes.len());
    match system {
        Value::String(text) => scan_detector_hits(text, "sys", hits),
        Value::Object(object) => {
            if let Some(Value::Array(parts)) = object.get("parts") {
                for (part_idx, part) in parts.iter().enumerate() {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        scan_detector_hits(text, &format!("sys:p{part_idx}"), hits);
                    }
                }
            } else if let Some(text) = object.get("text").and_then(Value::as_str) {
                scan_detector_hits(text, "sys", hits);
            }
        }
        Value::Array(parts) => {
            for (part_idx, part) in parts.iter().enumerate() {
                let text = part
                    .as_str()
                    .or_else(|| part.get("text").and_then(Value::as_str));
                if let Some(text) = text {
                    scan_detector_hits(text, &format!("sys:p{part_idx}"), hits);
                }
            }
        }
        _ => {}
    }
    (true, bytes)
}

#[derive(Default)]
struct GenerationConfigFacts {
    keys: Vec<String>,
    max_output_tokens: Option<u64>,
    thinking_level: Option<String>,
    response_mime_type: Option<String>,
    has_response_schema: bool,
}

fn scan_generation_config(root: &Map<String, Value>) -> GenerationConfigFacts {
    let Some(Value::Object(config)) = first_field(root, &["generationConfig", "generation_config"])
    else {
        return GenerationConfigFacts::default();
    };
    let keys = config
        .keys()
        .map(|key| normalize_generation_config_key(key).to_owned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let max_output_tokens =
        first_field(config, &["maxOutputTokens", "max_output_tokens"]).and_then(Value::as_u64);
    let thinking_level = first_field(config, &["thinkingConfig", "thinking_config"])
        .and_then(Value::as_object)
        .and_then(|thinking| first_field(thinking, &["thinkingLevel", "thinking_level"]))
        .and_then(Value::as_str)
        .and_then(normalize_thinking_level)
        .map(str::to_owned);
    let response_mime_type = first_field(config, &["responseMimeType", "response_mime_type"])
        .and_then(Value::as_str)
        .and_then(normalize_response_mime_type)
        .map(str::to_owned);
    let has_response_schema = first_field(
        config,
        &[
            "responseSchema",
            "responseJsonSchema",
            "response_schema",
            "response_json_schema",
        ],
    )
    .is_some();
    GenerationConfigFacts {
        keys,
        max_output_tokens,
        thinking_level,
        response_mime_type,
        has_response_schema,
    }
}

fn json_depth(value: &Value, cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| 1 + json_depth(item, cap - 1))
            .max()
            .unwrap_or(1),
        Value::Object(map) => map
            .values()
            .map(|val| 1 + json_depth(val, cap - 1))
            .max()
            .unwrap_or(1),
        _ => 1,
    }
}

/// 构建严格脱敏的结构化诊断摘要（绝不包含用户明文、原文片段或未加盐 SHA-256）
#[allow(dead_code)]
pub(crate) fn build_redacted_diagnostic_json(
    model: &str,
    operation: &str,
    event_kind: &str,
    inbound_body: &[u8],
    content_hmac: &str,
    tenant_hash: &str,
) -> String {
    build_redacted_diagnostic_json_with_version(
        model,
        operation,
        event_kind,
        inbound_body,
        content_hmac,
        tenant_hash,
        REWRITE_PROFILE_VERSION,
    )
}

pub(crate) fn build_redacted_diagnostic_json_with_version(
    model: &str,
    operation: &str,
    event_kind: &str,
    inbound_body: &[u8],
    content_hmac: &str,
    tenant_hash: &str,
    rewrite_version: &str,
) -> String {
    let mut role_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut part_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut tool_count = 0usize;
    let mut tool_schema_bytes = 0usize;
    let mut tool_schema_max_depth = 0usize;
    let mut detector_hits: Vec<String> = Vec::new();
    let mut turn_prefix_hmacs: Vec<String> = Vec::new();
    let mut has_system_instruction = false;
    let mut system_bytes = 0usize;
    let mut generation = GenerationConfigFacts::default();
    let mut safety_settings_count = 0usize;

    if let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(inbound_body) {
        (has_system_instruction, system_bytes) = scan_system_instruction(&root, &mut detector_hits);
        generation = scan_generation_config(&root);
        if let Some(Value::Array(settings)) =
            first_field(&root, &["safetySettings", "safety_settings"])
        {
            safety_settings_count = settings.len();
        }
        if let Some(Value::Array(contents)) = root.get("contents") {
            let mut prefix_acc = Vec::new();
            for (turn_idx, turn) in contents.iter().enumerate() {
                let role = turn
                    .get("role")
                    .and_then(Value::as_str)
                    .map_or("other", normalize_role_bucket);
                *role_hist.entry(role.to_owned()).or_insert(0) += 1;
                if let Ok(turn_bytes) = serde_json::to_vec(turn) {
                    prefix_acc.extend_from_slice(&turn_bytes);
                    if turn_prefix_hmacs.len() < 16 {
                        let h = keyed_hmac_hex("agy-turn-prefix/v1", &prefix_acc);
                        turn_prefix_hmacs.push(h[..16.min(h.len())].to_owned());
                    }
                }
                if let Some(Value::Array(parts)) = turn.get("parts") {
                    for (part_idx, part) in parts.iter().enumerate() {
                        if let Some(obj) = part.as_object() {
                            for (k, v) in obj {
                                *part_hist
                                    .entry(normalize_part_key(k).to_owned())
                                    .or_insert(0) += 1;
                                if k == "text"
                                    && let Some(text) = v.as_str()
                                {
                                    scan_detector_hits(
                                        text,
                                        &format!("c{turn_idx}:p{part_idx}"),
                                        &mut detector_hits,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(Value::Array(tools)) = root.get("tools") {
            for tool in tools {
                if let Some(Value::Array(decls)) = tool.get("functionDeclarations") {
                    tool_count += decls.len();
                    for decl in decls {
                        if let Ok(bytes) = serde_json::to_vec(decl) {
                            tool_schema_bytes += bytes.len();
                        }
                        tool_schema_max_depth = tool_schema_max_depth.max(json_depth(decl, 32));
                    }
                }
            }
        }
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let inbound_hmac = keyed_hmac_hex("agy-inbound/v1", inbound_body);
    json!({
        "ts": ts,
        "event": event_kind,
        "tenant_hmac": tenant_hash,
        "content_hmac": &content_hmac[..24.min(content_hmac.len())],
        "inbound_hmac": &inbound_hmac[..24.min(inbound_hmac.len())],
        "model": model,
        "operation": operation,
        "rewrite_version": rewrite_version,
        "size_bucket": size_bucket(inbound_body.len()),
        "role_hist": role_hist,
        "part_hist": part_hist,
        "tool_count": tool_count,
        "tool_schema_size_bucket": size_bucket(tool_schema_bytes),
        "tool_schema_depth": tool_schema_max_depth,
        "detector_hits": detector_hits,
        "turn_prefix_hmacs": turn_prefix_hmacs,
        "body_bytes": inbound_body.len(),
        "has_system_instruction": has_system_instruction,
        "system_size_bucket": if has_system_instruction { size_bucket(system_bytes) } else { "0" },
        "generation_config_keys": generation.keys,
        "max_output_tokens": generation.max_output_tokens,
        "thinking_level": generation.thinking_level,
        "response_mime_type": generation.response_mime_type,
        "has_response_schema": generation.has_response_schema,
        "safety_settings_count": safety_settings_count,
    })
    .to_string()
}
