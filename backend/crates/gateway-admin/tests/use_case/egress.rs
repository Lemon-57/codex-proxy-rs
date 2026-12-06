//! 验证附加出口输入在触达持久化端口前完成校验

use std::sync::{Arc, Mutex};

use gateway_admin::{
    model::{
        AdminErrorKind, Revision,
        provider_credentials::StartAuthorization,
        proxies::{AccountProxySelection, ProxyRecord, ProxyTestResult, TargetProbeResult},
    },
    ports::{
        proxy::{ProbeRoute, ProxyProbe},
        store::{
            EgressAccountsQuery, EgressCommit, EgressCommitInput, EgressReceipt, EgressSettings,
            UpdateEgressSettings,
        },
    },
};
use gateway_core::{
    account::OutboundProxy,
    routing::{ConfigRevision, ProviderKind},
    runtime::SnapshotControl,
};
use serde_json::json;

use super::{
    AdminHarness, UnavailableStore,
    accounts::{FakeProviderAdmin, context, events, recorded},
    proxies::TestProxies,
};

const MEMBER: &str = "http://CaseUser:Wire-Secret_~@127.0.0.1:30001/";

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

const CANONICAL_SLOT_URL: &str = "http://User._~:PaSs-._~@127.0.0.1:30000/";
// 与 mgmt-svc ba823674 的 egress/tests/test_egress_store.py 共用相同输入和期望
const URL_FIXTURES: [(&str, &str, Option<&str>); 9] = [
    ("canonical", CANONICAL_SLOT_URL, Some(CANONICAL_SLOT_URL)),
    (
        "legacy_no_slash",
        "http://User._~:PaSs-._~@127.0.0.1:30000",
        Some(CANONICAL_SLOT_URL),
    ),
    (
        "uppercase_scheme",
        "HTTP://User._~:PaSs-._~@127.0.0.1:30000/",
        Some(CANONICAL_SLOT_URL),
    ),
    (
        "uppercase_host",
        "http://User._~:PaSs-._~@LOCALHOST:30000/",
        None,
    ),
    (
        "lowercase_host",
        "http://User._~:PaSs-._~@localhost:30000/",
        None,
    ),
    (
        "percent_encoded_user",
        "http://%55ser._~:PaSs-._~@127.0.0.1:30000/",
        None,
    ),
    (
        "percent_encoded_password",
        "http://User._~:Pa%53s-._~@127.0.0.1:30000/",
        None,
    ),
    (
        "reserved_auth_character",
        "http://User._~:PaSs!-._~@127.0.0.1:30000/",
        None,
    ),
    (
        "credential_case",
        "http://user._~:pass-._~@127.0.0.1:30000/",
        Some("http://user._~:pass-._~@127.0.0.1:30000/"),
    ),
];

#[tokio::test]
async fn shared_urls_agree_on_commit_normalization_probe_and_primary_digest() {
    use gateway_admin::ports::store::{egress_url_sha256, parse_egress_member_url};
    use sha2::{Digest as _, Sha256};

    let probe = Arc::new(RecordingProbe::default());
    let mut harness = AdminHarness::new();
    harness.proxy_probe = probe.clone();
    let services = harness.build().await;
    let slot_digest = hex::encode(Sha256::digest(CANONICAL_SLOT_URL));
    for (label, url, canonical) in URL_FIXTURES {
        let proxy = OutboundProxy::parse(url).unwrap();
        let digest = egress_url_sha256(&proxy);
        assert_eq!(
            digest == slot_digest,
            canonical == Some(CANONICAL_SLOT_URL),
            "{label}"
        );
        if let Some(canonical) = canonical {
            assert_eq!(proxy.expose_url(), canonical, "{label}");
            assert_eq!(digest, hex::encode(Sha256::digest(canonical)), "{label}");
            services
                .proxies()
                .probe(ProbeRoute::Proxy(&proxy), false)
                .await
                .unwrap();
            assert_eq!(probe.0.lock().unwrap().take(), Some(proxy), "{label}");
        } else {
            assert!(
                parse_egress_member_url(proxy.expose_url()).is_none(),
                "{label}"
            );
        }
        let error = services
            .accounts()
            .commit_egress(command(url), &context("egress-test"))
            .await
            .unwrap_err();
        let (kind, code) = if canonical == Some(url) {
            (AdminErrorKind::Unavailable, "egress_store_unavailable")
        } else {
            (AdminErrorKind::Invalid, "egress_url_not_canonical")
        };
        assert_eq!((error.kind(), error.message()), (kind, code), "{label}");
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

#[tokio::test]
async fn oauth_start_rejects_explicit_and_saved_reserved_proxies_before_calling_provider() {
    let now = chrono::Utc::now();
    let events = events();
    let services = AdminHarness::new()
        .provider(FakeProviderAdmin::new("openai", events.clone()))
        .proxies(Arc::new(TestProxies {
            record: Some(ProxyRecord {
                enabled: true,
                auto_location: false,
                detected_location: None,
                location: None,
                id: "proxy_reserved".to_owned(),
                name: "reserved fixture".to_owned(),
                proxy: OutboundProxy::parse("socks5://[::ffff:0.0.0.0]:30001").unwrap(),
                revision: Revision::new(1).unwrap(),
                account_count: 0,
                last_test_at: None,
                last_test: None,
                created_at: now,
                updated_at: now,
            }),
            ..Default::default()
        }))
        .build()
        .await;
    let credentials = services
        .credentials()
        .for_provider(&ProviderKind::new("openai").unwrap())
        .unwrap();
    let start = |selection| StartAuthorization {
        context: context("oauth-egress"),
        name: "fixture account".to_owned(),
        reauthorization: None,
        outbound_proxy: Some(selection),
    };
    for selection in [
        AccountProxySelection::Url(OutboundProxy::parse("http://0x0:30000/").unwrap()),
        AccountProxySelection::Saved("proxy_reserved".to_owned()),
    ] {
        let error = credentials
            .start_authorization(start(selection))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), AdminErrorKind::Conflict);
        assert_eq!(error.message(), "egress_endpoint_reserved");
    }
    assert!(recorded(&events).is_empty());
    credentials
        .start_authorization(start(AccountProxySelection::Url(
            OutboundProxy::parse("http://127.0.0.1:29999/").unwrap(),
        )))
        .await
        .unwrap();
    assert_eq!(recorded(&events), ["provider.start_authorization"]);
}

#[derive(Default)]
pub(super) struct RecordingStore {
    digests: Mutex<Vec<String>>,
}

impl RecordingStore {
    pub(super) fn commit(&self, command: EgressCommit) -> EgressReceipt {
        let mut digests = self.digests.lock().unwrap();
        let replayed = digests.contains(&command.request_sha256);
        digests.push(command.request_sha256);
        EgressReceipt {
            account_id: command.account_id.to_string(),
            idempotency_key: command.idempotency_key,
            replayed,
            config_revision: Revision::new(41).unwrap(),
            members: Vec::new(),
        }
    }

    pub(super) fn settings(&self) -> (EgressSettings, Revision) {
        (
            EgressSettings {
                activated_at: None,
                group_writes_enabled: false,
                routing_enabled: false,
                revision: Revision::new(3).unwrap(),
            },
            Revision::new(63).unwrap(),
        )
    }
}

#[derive(Default)]
struct RecordingSnapshot(Mutex<Vec<u64>>);

impl SnapshotControl for RecordingSnapshot {
    fn publish_committed(&self, revision: ConfigRevision) -> futures::future::BoxFuture<'_, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().push(revision.get());
        })
    }
}

#[tokio::test]
async fn commit_digest_tracks_semantic_fields_and_only_a_new_receipt_publishes() {
    let store = Arc::new(RecordingStore::default());
    let snapshot = Arc::new(RecordingSnapshot::default());
    let services = AdminHarness::new()
        .accounts(Arc::new(UnavailableStore {
            egress: Some(store.clone()),
        }))
        .snapshot(snapshot.clone())
        .build()
        .await;
    let accounts = services.accounts();
    let context = context("egress-digest");
    let mut original = serde_json::to_value(command(MEMBER)).unwrap();
    original["expected"]["members"] =
        json!([{"position": 1, "endpoint": "http://127.0.0.1:30002/"}]);
    original["add"][0]["position"] = json!(2);
    let submit = |body: &str| accounts.commit_egress(serde_json::from_str(body).unwrap(), &context);
    let first = submit(&original.to_string()).await.unwrap();
    assert!(!first.replayed);
    assert_eq!(*snapshot.0.lock().unwrap(), [first.config_revision.get()]);

    let reordered = format!(
        r#"{{ "idempotencyKey": {},
        "expected": {{"planType": "pro", "members": {}, "primaryUrlSha256": {}, "outboundProxyId": "proxy_1" }},
        "add": {}, "accountId": {} }}"#,
        original["idempotencyKey"],
        original["expected"]["members"],
        original["expected"]["primaryUrlSha256"],
        original["add"],
        original["accountId"]
    );
    let replay = submit(&reordered).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.config_revision, first.config_revision);
    assert_eq!(*snapshot.0.lock().unwrap(), [first.config_revision.get()]);

    let mut plan = original.clone();
    plan["expected"]["planType"] = json!("prolite");
    let mut endpoint = original.clone();
    endpoint["expected"]["members"][0]["endpoint"] = json!("http://127.0.0.1:30003/");
    let mut position = original;
    position["add"][0]["position"] = json!(3);
    for variant in [plan, endpoint, position] {
        assert!(!submit(&variant.to_string()).await.unwrap().replayed);
    }
    let digests = store.digests.lock().unwrap();
    assert_eq!(digests.len(), 5);
    assert_eq!(digests[0], digests[1]);
    for digest in &digests[2..] {
        assert_ne!(digest, &digests[0]);
    }
}

#[tokio::test]
async fn settings_publish_the_config_revision_returned_by_the_store() {
    let store = Arc::new(RecordingStore::default());
    let (_, config_revision) = store.settings();
    let snapshot = Arc::new(RecordingSnapshot::default());
    let services = AdminHarness::new()
        .accounts(Arc::new(UnavailableStore {
            egress: Some(store),
        }))
        .snapshot(snapshot.clone())
        .build()
        .await;
    let settings = services
        .accounts()
        .update_egress_settings(
            UpdateEgressSettings {
                expected_revision: 2,
                group_writes_enabled: None,
                routing_enabled: Some(false),
            },
            &context("egress-settings"),
        )
        .await
        .unwrap();
    assert_ne!(settings.revision, config_revision);
    assert_eq!(*snapshot.0.lock().unwrap(), [config_revision.get()]);
}

#[tokio::test]
async fn default_store_reports_egress_unavailable_with_a_machine_code() {
    let services = AdminHarness::new().build().await;
    let error = services.accounts().egress_settings().await.unwrap_err();
    assert_eq!(error.kind(), AdminErrorKind::Unavailable);
    assert_eq!(error.message(), "egress_store_unavailable");
}
