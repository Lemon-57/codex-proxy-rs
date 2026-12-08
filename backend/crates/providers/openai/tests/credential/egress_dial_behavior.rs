//! 验证主出口阻断后，凭据刷新、替换、授权换票和头像读取均无 TCP 拨号

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use gateway_admin::{
    model::{
        MutationActor, MutationContext, Revision,
        accounts::AccountRecord,
        provider_credentials::{
            AuthorizationMutationTarget, AuthorizationOwnerBinding, CompleteAuthorization,
            PendingAuthorizationMutation, PrepareCredentialRefresh, PrepareCredentialRotation,
            ProviderDocument,
        },
    },
    ports::provider::{ProviderAdmin, ProviderAdminErrorKind},
};
use gateway_core::{
    account::{
        EgressMember, OpaqueProviderData, ProviderAccount, ProviderAccountId, UpstreamInfoReader,
    },
    policy::ClientApiKeyId,
    provider_ports::{
        NewOAuthPendingFlow, OAuthPendingBinding, OAuthPendingClaimOutcome,
        OAuthPendingConsumeOutcome, OAuthPendingFlowPort, OAuthPendingPutOutcome,
        OAuthPendingReleaseOutcome, ProviderArtifactProfile, ProviderArtifactProfileCachePort,
        ProviderConcurrencyPool, ProviderCredentialState, ProviderCredentialStatePort,
        ProviderLeaseAcquisition, ProviderLeasePort, ProviderLeaseRequest, ProviderSchedulingState,
        ProviderStoreError, ProviderStorePorts,
    },
    routing::ProviderKind,
};
use provider_openai::{OpenAiConfig, credential::ImportCodexOAuthCredential};
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};
use url::Url;

use crate::provider::support::{WAIT, assert_no_dial, proxy_at, set_egress_members};
use crate::support::{
    MemoryAccountStore, MemoryCooldownPort, MemorySessionAffinity, MemorySessionExclusions,
    catalog_cache, profile, runtime_policy, secret,
};

const ACCOUNT: &str = "acct_blocked_credential_dial";

#[derive(Default)]
struct CredentialPorts(Mutex<Option<NewOAuthPendingFlow>>);

impl ProviderLeasePort for CredentialPorts {
    fn load_state<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ProviderKind,
        _: &'a [ProviderAccountId],
        _: ProviderConcurrencyPool,
    ) -> BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        panic!("credential operations do not select model accounts")
    }

    fn try_acquire(
        &self,
        request: ProviderLeaseRequest,
    ) -> BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        assert!(matches!(
            request,
            ProviderLeaseRequest::Refresh(_) | ProviderLeaseRequest::RefreshCapacity(_)
        ));
        Box::pin(async { Ok(ProviderLeaseAcquisition::Acquired(Box::new(()))) })
    }
}

impl ProviderArtifactProfileCachePort for CredentialPorts {
    fn replace_if_newer(
        &self,
        _: ProviderArtifactProfile,
        _: Duration,
    ) -> BoxFuture<'_, Result<bool, ProviderStoreError>> {
        Box::pin(async { Ok(true) })
    }

    fn read<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<ProviderArtifactProfile>, ProviderStoreError>> {
        Box::pin(async { Ok(None) })
    }
}

impl ProviderCredentialStatePort for CredentialPorts {
    fn replace(&self, _: ProviderCredentialState) -> BoxFuture<'_, Result<(), ProviderStoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn read<'a>(
        &'a self,
        _: &'a ProviderAccountId,
    ) -> BoxFuture<'a, Result<Option<ProviderCredentialState>, ProviderStoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn clear<'a>(
        &'a self,
        _: &'a ProviderAccountId,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn record_refresh_backoff<'a>(
        &'a self,
        _: &'a ProviderAccountId,
        _: Duration,
    ) -> BoxFuture<'a, Result<u32, ProviderStoreError>> {
        Box::pin(async { Ok(1) })
    }

    fn clear_refresh_backoff<'a>(
        &'a self,
        _: &'a ProviderAccountId,
    ) -> BoxFuture<'a, Result<(), ProviderStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

impl OAuthPendingFlowPort for CredentialPorts {
    fn put_if_absent(
        &self,
        flow: NewOAuthPendingFlow,
    ) -> BoxFuture<'_, Result<OAuthPendingPutOutcome, ProviderStoreError>> {
        assert!(self.0.lock().unwrap().replace(flow).is_none());
        Box::pin(async { Ok(OAuthPendingPutOutcome::Stored) })
    }

    fn claim_if_owner<'a>(
        &'a self,
        provider: &'a ProviderKind,
        flow: &'a OAuthPendingBinding,
        owner: &'a OAuthPendingBinding,
        _: &'a OAuthPendingBinding,
        _: Duration,
    ) -> BoxFuture<'a, Result<OAuthPendingClaimOutcome, ProviderStoreError>> {
        let pending = self.0.lock().unwrap();
        let pending = pending.as_ref().expect("started authorization");
        assert_eq!(pending.provider_kind(), provider);
        assert_eq!(pending.flow(), flow);
        assert_eq!(pending.owner(), owner);
        let payload = pending.payload().clone();
        Box::pin(async { Ok(OAuthPendingClaimOutcome::Claimed(payload)) })
    }

    fn release_claim<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a OAuthPendingBinding,
        _: &'a OAuthPendingBinding,
        _: &'a OAuthPendingBinding,
    ) -> BoxFuture<'a, Result<OAuthPendingReleaseOutcome, ProviderStoreError>> {
        Box::pin(async { Ok(OAuthPendingReleaseOutcome::Released) })
    }

    fn consume_claim<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a OAuthPendingBinding,
        _: &'a OAuthPendingBinding,
        _: &'a OAuthPendingBinding,
    ) -> BoxFuture<'a, Result<OAuthPendingConsumeOutcome, ProviderStoreError>> {
        panic!("blocked authorization must not consume the pending flow")
    }
}

struct Fixture {
    admin: Arc<dyn ProviderAdmin>,
    store: Arc<MemoryAccountStore>,
    direct: TcpListener,
    primary: TcpListener,
    member: TcpListener,
}

impl Fixture {
    async fn new() -> Self {
        let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let member = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let store = Arc::new(MemoryAccountStore::default());
        let identity = profile("workspace_credential_dial");
        let claims = URL_SAFE_NO_PAD.encode(json!({"sub": identity.oauth_subject}).to_string());
        store
            .seed_oauth_credential(ImportCodexOAuthCredential {
                account_id: ACCOUNT.to_owned(),
                name: ACCOUNT.to_owned(),
                secret: secret(&format!("fixture.{claims}.signature")),
                verified_account: identity,
                next_refresh_at: None,
                enabled: true,
            })
            .await;
        store.set_egress(ACCOUNT, Some(proxy_at(primary.local_addr().unwrap())), None);
        set_egress_members(
            &store,
            ACCOUNT,
            [EgressMember::new(1, proxy_at(member.local_addr().unwrap()))],
        )
        .await;

        let mut config = OpenAiConfig::default();
        let runtime = tempfile::tempdir().unwrap();
        config
            .resolve_and_validate(&runtime.path().join("deploy"))
            .unwrap();
        config.api.base_url = format!("http://{}", direct.local_addr().unwrap());
        config.auth.oauth_token_endpoint = format!("{}/oauth/token", config.api.base_url);
        let ports = Arc::new(CredentialPorts::default());
        let bundle = provider_openai::initialize(
            config,
            ProviderStorePorts::new(
                store.clone(),
                ports.clone(),
                Arc::new(MemorySessionAffinity::default()),
                Arc::new(MemorySessionExclusions::default()),
                catalog_cache(),
                ports.clone(),
                ports.clone(),
                Arc::new(MemoryCooldownPort::new()),
                runtime_policy(),
                ports,
                Arc::new(crate::RecordingDiagnostics::default()),
            ),
            Arc::new(UpstreamInfoReader::default()),
        )
        .await
        .unwrap();
        Self {
            admin: bundle.admin,
            store,
            direct,
            primary,
            member,
        }
    }

    fn block_primary(&self) -> ProviderAccount {
        self.store.set_egress(ACCOUNT, None, None);
        let account = self.store.account(ACCOUNT).unwrap();
        assert!(account.egress_blocked());
        account
    }

    async fn assert_no_credential_dial(&self, blocked: &ProviderAccount) {
        assert_no_dial(&self.direct).await;
        assert_no_dial(&self.primary).await;
        assert_no_dial(&self.member).await;
        assert_eq!(self.store.account(ACCOUNT).as_ref(), Some(blocked));
    }
}

fn blocked_account_record(account: &ProviderAccount) -> AccountRecord {
    let now = Utc::now();
    AccountRecord {
        quota_paused: false,
        quota_settings: Default::default(),
        auto_use_quota_credits: false,
        supplier: None,
        manual_starts_at: None,
        manual_expires_at: None,
        scheduling_ends_at: None,
        outbound_proxy_id: None,
        outbound_proxy_enabled: false,
        egress_declared: true,
        egress_endpoints: account
            .egress()
            .members
            .iter()
            .map(|member| member.proxy().dial_endpoint())
            .collect(),
        notes: None,
        model_access: Default::default(),
        outbound_proxy: None,
        id: account.id().to_string(),
        provider_kind: account.provider().clone(),
        groups: Vec::new(),
        name: account.name().to_owned(),
        email: account.email().map(str::to_owned),
        upstream_user_id: account.upstream_user_id().map(str::to_owned),
        upstream_account_id: account.upstream_account_id().map(str::to_owned),
        plan_type: account.plan_type().map(str::to_owned),
        authentication_kind: account.authentication_kind().to_owned(),
        credential_revision: Revision::new(account.revision().get()).unwrap(),
        has_refresh_token: account.has_refresh_token(),
        access_token_expires_at: account.access_token_expires_at().map(DateTime::<Utc>::from),
        next_refresh_at: account.next_refresh_at().map(DateTime::<Utc>::from),
        enabled: account.enabled(),
        concurrency_limit: account.concurrency_limit(),
        weight: account.weight(),
        credential_state: account.credential_state(),
        credential_observed_at: now,
        quota: account.quota(),
        last_error_reason: None,
        last_error_message: None,
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn blocked_refresh_never_opens_a_tcp_connection() {
    let fixture = Fixture::new().await;
    let blocked = fixture.block_primary();
    let result = timeout(
        WAIT,
        fixture.admin.prepare_refresh(PrepareCredentialRefresh {
            account: blocked_account_record(&blocked),
        }),
    )
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ProviderAdminErrorKind::Unavailable);
    assert_eq!(error.public_message(), Some("令牌刷新服务暂不可用"));
    fixture.assert_no_credential_dial(&blocked).await;
}

#[tokio::test]
async fn blocked_replacement_refresh_token_never_opens_a_tcp_connection() {
    let fixture = Fixture::new().await;
    let blocked = fixture.block_primary();
    let material = json!({
        "supplied_refresh_token": "fixture-replacement-rt",
        "expected_credential_revision": blocked.revision().get(),
    });
    let result = timeout(
        WAIT,
        fixture.admin.prepare_rotation(PrepareCredentialRotation {
            account: blocked_account_record(&blocked),
            provider_material: ProviderDocument::new(OpaqueProviderData::new(
                material.as_object().unwrap().clone(),
            )),
        }),
    )
    .await
    .unwrap();
    assert_eq!(result.unwrap_err().kind(), ProviderAdminErrorKind::Invalid);
    fixture.assert_no_credential_dial(&blocked).await;
}

#[tokio::test]
async fn blocked_reauthorization_exchange_never_opens_a_tcp_connection() {
    let fixture = Fixture::new().await;
    let account = fixture.store.account(ACCOUNT).unwrap();
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "req_blocked_reauthorize".to_owned(),
    };
    let started = fixture
        .admin
        .start_authorization(PendingAuthorizationMutation::new(
            account.provider().clone(),
            AuthorizationMutationTarget::Reauthorize {
                account_id: account.id().clone(),
            },
            AuthorizationOwnerBinding::from_context(&context),
        ))
        .await
        .unwrap();
    let entry = Url::parse(&started.authorization_url).unwrap();
    let authorize_url = entry
        .query_pairs()
        .find(|(name, _)| name == "authorize_url")
        .expect("desktop OAuth entry contains the inner authorization URL")
        .1;
    let authorize = Url::parse(&authorize_url).unwrap();
    let state = authorize
        .query_pairs()
        .find(|(name, _)| name == "state")
        .unwrap()
        .1;
    let mut callback = Url::parse("http://127.0.0.1:1455/auth/callback").unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "fixture-authorization-code")
        .append_pair("state", &state);
    let blocked = fixture.block_primary();
    let result = timeout(
        WAIT,
        fixture.admin.complete_authorization(CompleteAuthorization {
            settings: None,
            context,
            flow_id: started.flow_id,
            callback_url: callback.into(),
            expected_identity_revision: std::num::NonZeroU64::new(blocked.revision().get()),
        }),
    )
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ProviderAdminErrorKind::Unavailable);
    assert_eq!(error.public_message(), Some("授权服务暂不可用"));
    fixture.assert_no_credential_dial(&blocked).await;
}

#[tokio::test]
async fn blocked_avatar_with_a_cached_source_never_opens_a_tcp_connection() {
    let fixture = Fixture::new().await;
    let account_id = ProviderAccountId::new(ACCOUNT).unwrap();
    let stats = fixture.admin.profile_statistics(&account_id);
    let primary = async {
        let (mut stream, _) = fixture.primary.accept().await.unwrap();
        let request = crate::transport::read_http_request_with_body(&mut stream).await;
        assert!(String::from_utf8_lossy(&request).contains("/api/codex/profiles/me"));
        let body = json!({
            "profile":{"profile_picture_url":"https://chatgpt.com/backend-api/estuary/public_content/enc/fixture-avatar="},
            "stats":{},
        }).to_string();
        stream.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    };
    let (stats, ()) = timeout(WAIT, async { tokio::join!(stats, primary) })
        .await
        .unwrap();
    stats.unwrap();
    let blocked = fixture.block_primary();
    let result = timeout(WAIT, fixture.admin.profile_avatar(&account_id))
        .await
        .unwrap();
    let Err(error) = result else {
        panic!("blocked avatar must fail");
    };
    assert_eq!(error.kind(), ProviderAdminErrorKind::Unavailable);
    fixture.assert_no_credential_dial(&blocked).await;
}
