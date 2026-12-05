//! 验证附加出口输入在触达持久化端口前完成校验

use std::sync::{Arc, Mutex};

use gateway_admin::{
    model::{
        AdminErrorKind,
        proxies::{ProxyTestResult, TargetProbeResult},
    },
    ports::{
        proxy::{ProbeRoute, ProxyProbe},
        store::{EgressAccountsQuery, EgressCommitInput, UpdateEgressSettings},
    },
};
use gateway_core::account::OutboundProxy;
use serde_json::json;

use super::{AdminHarness, accounts::context};

const MEMBER: &str = "http://CaseUser:Wire%40Secret@127.0.0.1:30001/";

#[derive(Default)]
struct RecordingProbe(Mutex<Option<OutboundProxy>>);

#[async_trait::async_trait]
impl ProxyProbe for RecordingProbe {
    async fn test_target(&self, _: &OutboundProxy, _: &str) -> TargetProbeResult {
        unreachable!()
    }

    async fn test(&self, route: ProbeRoute<'_>, _: bool) -> ProxyTestResult {
        let ProbeRoute::Proxy(proxy) = route else {
            panic!("expected explicit proxy")
        };
        *self.0.lock().unwrap() = Some(proxy.clone());
        ProxyTestResult {
            location: Default::default(),
            success: true,
            latency_ms: 1,
            exit_ip: None,
            exit_ipv4: None,
            exit_ipv6: None,
            message: "fixture".to_owned(),
        }
    }
}

fn command(json_url: &str) -> EgressCommitInput {
    serde_json::from_value(json!({
        "accountId":"acct_egress", "idempotencyKey":"egress-test-01",
        "expected":{"outboundProxyId":"proxy_1", "primaryUrlSha256":"0".repeat(64), "planType":"pro", "members":[]},
        "add":[{"position":1, "proxyUrl":json_url}],
    })).unwrap()
}

#[tokio::test]
async fn egress_commit_requires_the_same_proxy_projection_used_to_probe_with_canonical_spelling() {
    let probe = Arc::new(RecordingProbe::default());
    let mut harness = AdminHarness::new();
    harness.proxy_probe = probe.clone();
    let services = harness.build().await;
    // 与 gateway-store 的 activation_plan_and_primary_cas 用例使用同一组主出口 URL
    for (url, canonical) in [
        (
            "http://UsEr:Pa%2fSs@127.0.0.1:28900/",
            "http://UsEr:Pa%2fSs@127.0.0.1:28900/",
        ),
        (
            "HTTP://UsEr:Pa%2fSs@127.0.0.1:28900",
            "http://UsEr:Pa%2fSs@127.0.0.1:28900/",
        ),
        (
            "http://user:Pa%2FSs@127.0.0.1:28900/",
            "http://user:Pa%2FSs@127.0.0.1:28900/",
        ),
    ] {
        let proxy = OutboundProxy::parse(url).unwrap();
        assert_eq!(proxy.expose_url(), canonical);
        assert_eq!(proxy.endpoint(), "http://127.0.0.1:28900/");
        services
            .proxies()
            .probe(ProbeRoute::Proxy(&proxy), false)
            .await
            .unwrap();
        assert_eq!(probe.0.lock().unwrap().take(), Some(proxy));
    }
    for (url, canonical, is_canonical) in [
        (MEMBER, MEMBER, true),
        (MEMBER.trim_end_matches('/'), MEMBER, false),
        (
            "HTTP://CaseUser:Wire%40Secret@127.0.0.1:30001/",
            MEMBER,
            false,
        ),
        (
            "http://caseuser:Wire%40Secret@127.0.0.1:30001/",
            "http://caseuser:Wire%40Secret@127.0.0.1:30001/",
            true,
        ),
    ] {
        let proxy = OutboundProxy::parse(url).unwrap();
        assert_eq!(proxy.expose_url(), canonical);
        assert_eq!(proxy.endpoint(), "http://127.0.0.1:30001/");
        services
            .proxies()
            .probe(ProbeRoute::Proxy(&proxy), false)
            .await
            .unwrap();
        assert_eq!(probe.0.lock().unwrap().take(), Some(proxy));
        let error = services
            .accounts()
            .commit_egress(command(url), &context("egress-test"))
            .await
            .unwrap_err();
        if is_canonical {
            assert_eq!(error.kind(), AdminErrorKind::Unavailable);
        } else {
            assert_eq!(error.kind(), AdminErrorKind::Invalid);
            assert_eq!(error.message(), "egress_url_not_canonical");
        }
    }
}

#[tokio::test]
async fn invalid_commit_receipt_cursor_and_settings_inputs_do_not_reach_the_store() {
    let services = AdminHarness::new().build().await;
    let accounts = services.accounts();
    let mut input = command(MEMBER);
    input.expected.plan_type = "team".to_owned();
    let context = context("egress-invalid");
    let invalid = [
        accounts.commit_egress(input, &context).await.unwrap_err(),
        accounts.egress_receipt("short").await.unwrap_err(),
        accounts
            .egress_accounts(EgressAccountsQuery {
                account_id: Some("acct_egress".to_owned()),
                after_id: Some("acct_other".to_owned()),
                created_since: None,
                limit: None,
            })
            .await
            .unwrap_err(),
        accounts
            .update_egress_settings(
                UpdateEgressSettings {
                    expected_revision: 1,
                    group_writes_enabled: None,
                    routing_enabled: None,
                },
                &context,
            )
            .await
            .unwrap_err(),
    ];
    for error in invalid {
        assert_eq!(error.kind(), AdminErrorKind::Invalid);
        assert_eq!(error.message(), "egress_invalid_request");
    }
}
