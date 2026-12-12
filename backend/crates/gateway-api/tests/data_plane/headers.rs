//! 验证网关内部控制头过滤

use axum::http::{HeaderMap, HeaderValue};

#[path = "../../src/data_plane/headers.rs"]
#[allow(dead_code)]
mod implementation;
use implementation::passthrough_request_headers;

#[test]
fn passthrough_strips_internal_gateway_billing_and_control_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-sub2api-billing-route",
        HeaderValue::from_static("apilax"),
    );
    headers.insert(
        "x-sub2api-billing-proof",
        HeaderValue::from_static("sig123"),
    );
    headers.insert("x-cpr-tenant-id", HeaderValue::from_static("tenant-1"));
    headers.insert("x-newapi-trace", HeaderValue::from_static("trace-1"));
    headers.insert("x-codex-turn-state", HeaderValue::from_static("turn-1"));
    headers.insert("session-id", HeaderValue::from_static("sess-1"));

    let forwarded: Vec<String> = passthrough_request_headers(&headers)
        .map(|(name, _)| name.as_str().to_owned())
        .collect();
    assert!(!forwarded.iter().any(|h| h.starts_with("x-sub2api-")));
    assert!(!forwarded.iter().any(|h| h.starts_with("x-cpr-")));
    assert!(!forwarded.iter().any(|h| h.starts_with("x-newapi-")));
    assert!(forwarded.iter().any(|h| h == "x-codex-turn-state"));
    assert!(forwarded.iter().any(|h| h == "session-id"));
}
