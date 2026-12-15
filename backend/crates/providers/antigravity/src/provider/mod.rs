//! Core Provider 的能力投影和单次请求执行

mod affinity;
mod candidates;
mod chat;
mod chat_replay;
mod count;
mod execution;
mod feedback;
pub(crate) mod health;
pub(crate) mod pacing;
pub(crate) mod refusal_guard;
mod selection;
pub(crate) mod workers;

use crate::{
    credential::CredentialService, credential::catalog::CatalogService,
    credential::quota::QuotaService, profile::ReleaseService,
};
use async_trait::async_trait;
use gateway_core::{
    account::{AccountFeedbackStats, ProviderAccountId, ProviderAccountStore},
    concurrency::ConcurrencyWaitQueue,
    engine::{
        AttemptContext,
        provider::{Provider, ProviderRequest, ProviderStream},
    },
    error::{ErrorSource, ProviderError, ProviderErrorKind},
    provider_ports::{
        ProviderCooldownPort, ProviderLeasePort, ProviderRefusalGuardPort,
        ProviderSessionAffinityPort, ProviderStorePorts,
    },
    routing::{ProviderCatalogGeneration, ProviderKind, ProviderModelCapabilities},
};
use std::sync::{Arc, Mutex};

pub(crate) struct AntigravityProvider {
    kind: ProviderKind,
    credentials: Arc<CredentialService>,
    quota: Arc<QuotaService>,
    accounts: Arc<dyn ProviderAccountStore>,
    leases: Arc<dyn ProviderLeasePort>,
    cooldowns: Arc<dyn ProviderCooldownPort>,
    session_affinity: Arc<dyn ProviderSessionAffinityPort>,
    waiting: ConcurrencyWaitQueue<ProviderAccountId>,
    catalog: Arc<CatalogService>,
    release: Arc<ReleaseService>,
    origin: url::Url,
    clients: crate::transport::ClientPool,
    replay: Arc<chat_replay::ReplayCache>,
    feedback: Arc<AccountFeedbackStats>,
    health_evidence: Mutex<health::HealthEvidence>,
    refusal_guard: Arc<dyn ProviderRefusalGuardPort>,
    refusal_guard_policy: refusal_guard::RefusalGuardPolicy,
    tuning: pacing::RuntimeTuningPolicy,
    pacer: Arc<pacing::AccountPacer>,
    sample_capture: Option<Arc<pacing::Bare429SampleCapture>>,
}

impl AntigravityProvider {
    pub(crate) fn new(
        kind: ProviderKind,
        ports: &ProviderStorePorts,
        credentials: Arc<CredentialService>,
        catalog: Arc<CatalogService>,
        quota: Arc<QuotaService>,
        release: Arc<ReleaseService>,
        origin: url::Url,
    ) -> Self {
        // Validate the built-in pricing literals before handling requests.
        let _ = crate::billing::defaults();
        Self {
            credentials,
            quota,
            accounts: ports.accounts(),
            leases: ports.leases(),
            cooldowns: ports.cooldowns(),
            session_affinity: ports.session_affinity(),
            waiting: Default::default(),
            kind,
            catalog,
            release,
            origin,
            clients: Default::default(),
            replay: Default::default(),
            feedback: ports.account_feedback(),
            health_evidence: Default::default(),
            refusal_guard: ports.refusal_guard(),
            refusal_guard_policy: refusal_guard::RefusalGuardPolicy::default(),
            tuning: pacing::RuntimeTuningPolicy::default(),
            pacer: Arc::new(pacing::AccountPacer::default()),
            sample_capture: None,
        }
    }

    /// 装配时注入护栏策略（生产由进程环境推导，测试可直接注入）
    #[must_use]
    pub(crate) const fn with_refusal_guard_policy(
        mut self,
        policy: refusal_guard::RefusalGuardPolicy,
    ) -> Self {
        self.refusal_guard_policy = policy;
        self
    }

    /// 装配时注入协议兼容、账号节拍与诊断样本策略
    #[must_use]
    pub(crate) fn with_runtime_tuning(mut self, tuning: pacing::RuntimeTuningPolicy) -> Self {
        self.sample_capture = pacing::Bare429SampleCapture::from_policy(&tuning);
        self.tuning = tuning;
        self
    }
}

#[async_trait]
impl Provider for AntigravityProvider {
    fn is_direct_account(&self, authentication_kind: &str) -> bool {
        crate::credential::Authentication::is_direct_account_kind(authentication_kind)
    }

    fn default_request_profile(
        &self,
    ) -> Result<Option<gateway_core::account::OpaqueProviderData>, ProviderError> {
        Ok(Some(
            crate::profile::default_profile(&self.release).frozen(),
        ))
    }

    fn resolve_request_profile(
        &self,
        configuration: &gateway_core::account::OpaqueProviderData,
    ) -> Result<gateway_core::account::OpaqueProviderData, ProviderError> {
        crate::profile::resolve(configuration, &self.release)
            .map(|profile| profile.frozen())
            .map_err(|_| {
                crate::transport::unsent(gateway_core::error::ProviderErrorKind::InvalidRequest)
            })
    }

    fn name(&self) -> &str {
        self.kind.as_str()
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::new(
            self.catalog
                .generation
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        self.catalog.capabilities().await
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        self.execute_native(request, context).await
    }

    async fn query_client_model_catalog(
        &self,
        _client_api_key_id: &gateway_core::policy::ClientApiKeyId,
        scope: &gateway_core::account::scope::FrozenAccountScope,
        protocol: &str,
        _client_version: &str,
        _peer_route: Option<&http::HeaderValue>,
        _has_upstream_adapters: bool,
    ) -> Result<
        Option<Vec<gateway_core::routing::ProviderModelDescriptor>>,
        gateway_core::routing::ProviderCatalogUnavailable,
    > {
        if protocol != gateway_protocol::genai::GENAI_PROTOCOL {
            return Ok(None);
        }
        self.catalog
            .client_model_catalog(scope)
            .await
            .map(Some)
            .map_err(|_| gateway_core::routing::ProviderCatalogUnavailable)
    }
}

fn unavailable(error: impl Into<ErrorSource>) -> ProviderError {
    crate::transport::unsent(ProviderErrorKind::ProviderInfrastructureUnavailable)
        .with_source(error)
}
