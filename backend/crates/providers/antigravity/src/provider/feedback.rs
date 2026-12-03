//! 按实际发送状态记录账号失败和模型冷却

use super::AntigravityProvider;
use crate::transport::health;
use gateway_core::{
    account::{AccountEligibilityPolicy, AccountErrorReason, ProviderAccount, ProviderAccountId},
    error::{ProviderError, ProviderErrorKind as Kind},
    provider_ports::{ProviderCooldownScope, ProviderScopedCooldown},
    routing::UpstreamModelId,
    upstream::UpstreamSendState,
};
use std::time::{Duration, Instant, SystemTime};

const BARE_429_COOLDOWN: Duration = Duration::from_secs(5);

impl AntigravityProvider {
    pub(super) fn record_generation_health(
        &self,
        account: &ProviderAccount,
        model: &UpstreamModelId,
        eligibility: AccountEligibilityPolicy,
        error: ProviderError,
        observed_at: SystemTime,
        send_seq: u64,
        tokens: [&str; 2],
    ) -> ProviderError {
        let Some(failure) = health::classify_generation(
            account.authentication_kind(),
            &error,
            model.as_str(),
            &tokens,
        ) else {
            return error;
        };
        let confirmed = failure.reason != AccountErrorReason::UpstreamNotFound || {
            let mut evidence = self
                .health_evidence
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            evidence.strike(model.as_str(), account.id(), send_seq, Instant::now())
        };
        let repeats_recheck_class = eligibility
            == AccountEligibilityPolicy::AntigravityHealthRecheck
            && account.last_error_reason() == Some(failure.reason);
        if eligibility.allows_account_state_mutation(account.enabled())
            && confirmed
            && !repeats_recheck_class
        {
            let store = self.accounts.clone();
            let gate = self.quota.health_mark_gate().clone();
            let account = account.clone();
            tokio::spawn(async move {
                health::mark_health(store.as_ref(), &gate, &account, failure, observed_at).await;
            });
        }
        error
            .with_kind(Kind::PermissionDenied)
            .with_replay_safe()
            .with_pre_delivery_retry()
    }

    pub(super) fn record_generation_success(
        &self,
        model: &UpstreamModelId,
        account: &ProviderAccountId,
        send_seq: u64,
    ) {
        let mut evidence = self
            .health_evidence
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        evidence.success(model.as_str(), account, send_seq, Instant::now());
    }

    pub(super) fn clear_generation_health(
        &self,
        account: &ProviderAccount,
        reason: AccountErrorReason,
        observed_at: SystemTime,
    ) {
        let store = self.accounts.clone();
        let account = account.clone();
        tokio::spawn(async move {
            health::clear_health(store.as_ref(), &account, reason, observed_at).await;
        });
    }

    pub(super) async fn record_failure(
        &self,
        account: &ProviderAccount,
        model: &UpstreamModelId,
        records_account_feedback: bool,
        error: ProviderError,
    ) -> ProviderError {
        let is_retryable_503 =
            error.kind() == Kind::Unavailable && error.upstream_status() == Some(503);
        if crate::transport::is_bare_generic_429(&error) {
            return error;
        }
        if error.send_state() != UpstreamSendState::Sent
            || !(matches!(error.kind(), Kind::Unauthorized | Kind::RateLimited) || is_retryable_503)
        {
            return error;
        }
        // 明确拒绝没有生成结果；换号仍受 Core 的交付屏障、范围与预算约束
        let error = error.with_replay_safe().with_pre_delivery_retry();
        if !records_account_feedback {
            return error;
        }
        let feedback = async {
            match error.kind() {
                Kind::Unauthorized => {
                    if account.authentication_kind() == crate::credential::api_key::API_KEY {
                        self.accounts
                            .apply_state_change(gateway_core::account::AccountStateChange {
                                account_id: account.id().clone(),
                                expected_revision: account.revision(),
                                credential_state: gateway_core::account::CredentialState::Invalid,
                                observed_at: SystemTime::now(),
                                error_reason: Some(
                                    gateway_core::account::AccountErrorReason::CredentialInvalid,
                                ),
                                message: Some("上游拒绝 API Key".into()),
                            })
                            .await
                            .map_err(|_| ())?;
                        return Ok(());
                    }
                    // 资源服务拒绝 AT 不能证明 RT 失效，续期仍由已有 OAuth worker 负责
                    self.accounts
                        .expire_access_token(account, SystemTime::now())
                        .await
                        .map_err(|_| ())?;
                }
                Kind::RateLimited => {
                    let delay = error.retry_after().unwrap_or(BARE_429_COOLDOWN);
                    if let Some(until) = SystemTime::now().checked_add(delay) {
                        self.cooldowns
                            .put_scoped_if_later(ProviderScopedCooldown::new(
                                account.id().clone(),
                                account.revision(),
                                ProviderCooldownScope::upstream_model(model.clone()),
                                until,
                            ))
                            .await
                            .map_err(|_| ())?;
                    }
                }
                _ => {}
            }
            Ok::<(), ()>(())
        };
        if !matches!(
            tokio::time::timeout(Duration::from_millis(100), feedback).await,
            Ok(Ok(()))
        ) {
            tracing::warn!("Antigravity 失败反馈未能写入共享状态");
        }
        error
    }
}
