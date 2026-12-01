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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefusalGuardPolicy {
    pub shadow_enabled: bool,
    pub enforce_enabled: bool,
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
pub(crate) fn build_redacted_diagnostic_json(
    model: &str,
    operation: &str,
    event_kind: &str,
    inbound_body: &[u8],
    content_hmac: &str,
    tenant_hash: &str,
) -> String {
    let mut role_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut part_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut tool_count = 0usize;
    let mut tool_schema_bytes = 0usize;
    let mut tool_schema_max_depth = 0usize;
    let mut detector_hits: Vec<String> = Vec::new();
    let mut turn_prefix_hmacs: Vec<String> = Vec::new();

    if let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(inbound_body) {
        if let Some(Value::Array(contents)) = root.get("contents") {
            let mut prefix_acc = Vec::new();
            for (turn_idx, turn) in contents.iter().enumerate() {
                let role = turn
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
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
                                *part_hist.entry(k.clone()).or_insert(0) += 1;
                                if k == "text"
                                    && let Some(text) = v.as_str()
                                {
                                    let lower = text.to_ascii_lowercase();
                                    for (id, needle) in [
                                        ("claude_code", "claude code"),
                                        ("codex_cli", "codex cli"),
                                        ("opencode", "opencode"),
                                        ("billing_header", "x-anthropic-billing-header"),
                                    ] {
                                        if lower.contains(needle) && detector_hits.len() < 16 {
                                            detector_hits.push(format!("{id}:c{turn_idx}:p{part_idx}"));
                                        }
                                    }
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
        "rewrite_version": REWRITE_PROFILE_VERSION,
        "size_bucket": size_bucket(inbound_body.len()),
        "role_hist": role_hist,
        "part_hist": part_hist,
        "tool_count": tool_count,
        "tool_schema_size_bucket": size_bucket(tool_schema_bytes),
        "tool_schema_depth": tool_schema_max_depth,
        "detector_hits": detector_hits,
        "turn_prefix_hmacs": turn_prefix_hmacs,
    })
    .to_string()
}
