//! 验证插件账号 HTTP 只使用有效主出口，并阻断有组账号的默认出口回落

use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use gateway_admin::{
    model::{
        AdminError, MutationContext, Revision,
        accounts::AccountRecord,
        plugins::{
            instances::{PluginInstance, PluginInstanceSnapshot},
            management::PluginManagementRequest,
        },
        provider_credentials::{
            PluginAccountCredential, PluginAccountListQuery, PluginAccountPage,
            PluginAccountSaveResult, PreparedPluginAccountSave,
        },
        quota_history::{QuotaHistoryPage, QuotaHistoryQuery},
    },
    ports::{
        plugin_accounts::PluginAccountAccess, plugin_management::PluginManagement,
        plugins::PluginPackageInspector,
    },
};
use gateway_core::{
    account::{AccountWeight, CredentialState, OutboundProxy, ProviderAccountId, QuotaState},
    routing::{ConfigRevision, ProviderKind, extensions::ExtensionPreparationPort},
};
use gateway_plugin_runtime::{PackageInspector, PackageLimits, PluginRuntime, PluginRuntimeConfig};
use gateway_plugin_sdk::{Capability, Contributions, Stage};
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use crate::support::{contribution, package_with_contributions, store::Store, worker};

struct Accounts(OutboundProxy);

#[async_trait]
impl PluginAccountAccess for Accounts {
    async fn get_runtime(&self, id: &ProviderAccountId) -> Result<AccountRecord, AdminError> {
        let (egress_declared, outbound_proxy_enabled, outbound_proxy) = match id.as_str() {
            "acct_group_disabled" => (true, false, Some(self.0.clone())),
            "acct_group_missing" => (true, true, None),
            "acct_group_ready" => (true, true, Some(self.0.clone())),
            "acct_legacy" => (false, false, Some(self.0.clone())),
            _ => panic!("unexpected fixture account: {id}"),
        };
        let at = "2026-01-01T00:00:00Z".parse().unwrap();
        Ok(AccountRecord {
            id: id.as_str().into(),
            provider_kind: ProviderKind::new("openai").unwrap(),
            name: "fixture".into(),
            enabled: true,
            outbound_proxy,
            outbound_proxy_enabled,
            egress_declared,
            egress_endpoints: egress_declared
                .then(|| self.0.dial_endpoint())
                .into_iter()
                .collect(),
            authentication_kind: "oauth".into(),
            credential_revision: Revision::new(1).unwrap(),
            credential_state: CredentialState::Ready,
            credential_observed_at: at,
            weight: AccountWeight::DEFAULT,
            quota: QuotaState::unknown(),
            quota_paused: false,
            quota_settings: Default::default(),
            auto_use_quota_credits: false,
            groups: Vec::new(),
            model_access: Default::default(),
            supplier: None,
            manual_starts_at: None,
            manual_expires_at: None,
            scheduling_ends_at: None,
            outbound_proxy_id: None,
            notes: None,
            email: None,
            upstream_user_id: None,
            upstream_account_id: None,
            plan_type: None,
            has_refresh_token: false,
            access_token_expires_at: None,
            next_refresh_at: None,
            concurrency_limit: None,
            last_error_reason: None,
            last_error_message: None,
            created_at: at,
            updated_at: at,
        })
    }

    async fn list(&self, _: PluginAccountListQuery) -> Result<PluginAccountPage, AdminError> {
        unreachable!("account HTTP does not list accounts")
    }

    async fn get_credential(
        &self,
        _: &ProviderAccountId,
    ) -> Result<PluginAccountCredential, AdminError> {
        unreachable!("account HTTP does not export credentials")
    }

    async fn quota_history(
        &self,
        _: &ProviderAccountId,
        _: QuotaHistoryQuery,
    ) -> Result<QuotaHistoryPage, AdminError> {
        unreachable!("account HTTP does not read quota history")
    }

    async fn save(
        &self,
        _: PreparedPluginAccountSave,
        _: &MutationContext,
    ) -> Result<PluginAccountSaveResult, AdminError> {
        unreachable!("account HTTP does not mutate accounts")
    }
}

#[tokio::test]
async fn grouped_http_callback_rejects_disabled_and_missing_primary_before_dialing() {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&target)
        .await;
    let proxy = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(202))
        .mount(&proxy)
        .await;
    let accounts: Arc<dyn PluginAccountAccess> =
        Arc::new(Accounts(OutboundProxy::parse(&proxy.uri()).unwrap()));
    let cache = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let version: semver::Version = "1.0.0".parse().unwrap();
    let limits = PackageLimits::default();
    let artifact = PackageInspector::new(limits, version.clone())
        .inspect(
            package_with_contributions(
                worker(),
                Contributions::from([contribution(
                    Capability::Management,
                    vec![Stage::Management],
                    vec![],
                    vec![],
                )]),
            ),
            None,
        )
        .await
        .unwrap();
    let queries: Vec<_> = ["acct_group_disabled", "acct_group_missing", "acct_group_ready", "acct_legacy"]
        .into_iter()
        .map(|id| json!({
            "method": "host.http.account",
            "params": {
                "account_id": id,
                "credential_revision": 1,
                "request": {"method": "GET", "url": format!("{}/{id}", target.uri()), "headers": []},
            },
        }))
        .collect();
    let instance = PluginInstance {
        id: "egress-fixture".into(),
        name: "fixture".into(),
        artifact_sha256: artifact.metadata.sha256.clone(),
        enabled: true,
        trusted_process: true,
        configuration: json!({
            "management_registration": {"routes":[{"method":"GET","path":"verify","request_content_types":[],"response_content_types":["application/json"]}]},
            "data_queries": queries,
            "sdk_session": true,
        }),
        secrets: BTreeMap::new(),
        bindings: vec![],
        revision: Revision::new(1).unwrap(),
    };
    let store = Arc::new(Store {
        artifacts: BTreeMap::from([(artifact.metadata.sha256.clone(), artifact)]),
        snapshot: Mutex::new(PluginInstanceSnapshot {
            config_revision: Revision::new(1).unwrap(),
            instances: vec![instance],
        }),
    });
    let runtime = PluginRuntime::new(
        store.clone(),
        store,
        PluginRuntimeConfig {
            cache_directory: cache.path().to_owned(),
            host_version: version,
            package_limits: limits,
            rpc_limits: Default::default(),
            restart_circuit: Default::default(),
        },
        Arc::new(gateway_host::outbound::HttpClient::new().unwrap()),
        Arc::new(gateway_host::process::ProcessSupervisor::new(
            NonZeroUsize::new(16).unwrap(),
        )),
    );
    runtime.bind_account_ports(&accounts).unwrap();
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let view = runtime.views(&generation).await.unwrap().remove(0);
    let response = runtime
        .handle(
            &generation,
            &view.target,
            PluginManagementRequest {
                request_context: None,
                headers: vec![],
                method: "GET".into(),
                path: "verify".into(),
                query: String::new(),
                content_type: None,
                body: vec![],
                request_id: "egress-http-fixture".into(),
            },
        )
        .await
        .unwrap();
    drop(generation);
    runtime.shutdown().await;

    let results: Vec<Value> = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(results[0]["error"], "conflict", "{results:?}");
    assert_eq!(results[1]["error"], "conflict", "{results:?}");
    assert_eq!(results[2]["status"], 202, "{results:?}");
    assert_eq!(results[3]["status"], 201, "{results:?}");
    let direct_requests = target.received_requests().await.unwrap();
    assert_eq!(direct_requests.len(), 1);
    assert_eq!(direct_requests[0].url.path(), "/acct_legacy");
    let proxy_requests = proxy.received_requests().await.unwrap();
    assert_eq!(proxy_requests.len(), 1);
    assert_eq!(proxy_requests[0].url.path(), "/acct_group_ready");
}
