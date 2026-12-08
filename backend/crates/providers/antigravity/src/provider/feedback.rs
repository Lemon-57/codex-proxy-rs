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

const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(5);

impl AntigravityProvider {
    pub(super) fn record_generation_health(
        &self,
        account: &ProviderAccount,
        model: &UpstreamModelId,
        eligibility: AccountEligibilityPolicy,
        error: &ProviderError,
        send: (SystemTime, u64),
        secrets: &[&str],
    ) -> bool {
        let (observed_at, send_seq) = send;
        let Some(failure) = health::classify_generation(
            account.authentication_kind(),
            error,
            model.as_str(),
            secrets,
        ) else {
            return false;
        };
        // 独立的账号停用原因优先于同时附带的验证提示
        if failure.reason == AccountErrorReason::AccountUnverified
            && matches!(
                crate::transport::account_rejection(error),
                Some(crate::transport::AccountRejection::Banned)
            )
            && error
                .upstream_code()
                .is_some_and(|code| code.as_str() != "TOS_VIOLATION")
        {
            return false;
        }
        let confirmed = failure.reason != AccountErrorReason::UpstreamNotFound || {
            let mut evidence = self
                .health_evidence
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            evidence.strike(model.as_str(), account.id(), send_seq, Instant::now())
        };
        if confirmed {
            self.queue_health_mark(account, eligibility, failure, observed_at);
        }
        true
    }

    fn queue_health_mark(
        &self,
        account: &ProviderAccount,
        eligibility: AccountEligibilityPolicy,
        failure: health::AccountHealthFailure,
        observed_at: SystemTime,
    ) {
        let repeats_recheck_class = eligibility
            == AccountEligibilityPolicy::AntigravityHealthRecheck
            && account.last_error_reason() == Some(failure.reason);
        if eligibility.allows_account_state_mutation(account.enabled()) && !repeats_recheck_class {
            let store = self.accounts.clone();
            let gate = self.quota.health_mark_gate().clone();
            let account = account.clone();
            tokio::spawn(async move {
                health::mark_health(store.as_ref(), &gate, &account, failure, observed_at).await;
            });
        }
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
        eligibility: AccountEligibilityPolicy,
        error: ProviderError,
        observed_at: SystemTime,
        secrets: &[&str],
    ) -> ProviderError {
        if error.send_state() != UpstreamSendState::Sent
            || crate::transport::is_bare_generic_429(&error)
        {
            return error;
        }
        // 数据面只标记已确认的 OAuth 账号拒绝，TOS 仍须通过生成健康分类
        if let Some(rejection) = crate::transport::account_rejection(&error) {
            if account.authentication_kind() == "oauth"
                && error
                    .upstream_code()
                    .is_some_and(|code| code.as_str() != "TOS_VIOLATION")
                && error.raw_upstream_error().is_some_and(|raw| {
                    !secrets
                        .iter()
                        .any(|secret| !secret.is_empty() && raw.as_str().contains(secret))
                })
            {
                let failure = match rejection {
                    crate::transport::AccountRejection::VerificationRequired => {
                        let challenge =
                            crate::transport::account::validation_challenge_from_error(&error);
                        health::AccountHealthFailure::validation(
                            challenge
                                .as_ref()
                                .and_then(|value| value.message.as_deref()),
                            challenge.as_ref().map(|value| value.url.as_str()),
                            secrets,
                        )
                    }
                    crate::transport::AccountRejection::Banned => health::AccountHealthFailure {
                        reason: AccountErrorReason::AccountBanned,
                        message: "Google 已停用账号".into(),
                    },
                };
                self.queue_health_mark(account, eligibility, failure, observed_at);
            }
            return error.with_retry_prohibited();
        }
        if crate::transport::is_request_rejection(&error) {
            return error.with_retry_prohibited();
        }
        // 换号仍受 Core 的交付屏障、范围与预算约束
        let is_retryable_503 =
            error.kind() == Kind::Unavailable && error.upstream_status() == Some(503);
        let error = if !error.retry_is_prohibited()
            && (is_retryable_503
                || matches!(
                    error.kind(),
                    Kind::Unauthorized
                        | Kind::RateLimited
                        | Kind::QuotaExhausted
                        | Kind::UpstreamCapacityUnavailable
                )) {
            error.with_replay_safe().with_pre_delivery_retry()
        } else {
            error
        };
        if !eligibility.allows_account_state_mutation(account.enabled()) {
            return error;
        }
        if error.kind() == Kind::Unauthorized {
            crate::credential::record_account_failure(
                self.accounts.as_ref(),
                self.quota.health_mark_gate(),
                account,
                &error,
            )
            .await;
        }
        if !matches!(
            error.kind(),
            Kind::RateLimited | Kind::QuotaExhausted | Kind::UpstreamCapacityUnavailable
        ) {
            return error;
        }
        let grouped =
            error.kind() == Kind::QuotaExhausted && account.authentication_kind() == "oauth";
        let now = SystemTime::now();
        let Some(until) = error
            .retry_after()
            .or_else(|| grouped.then_some(crate::credential::quota::QUOTA_RETRY_FALLBACK))
            .or_else(|| (error.kind() == Kind::RateLimited).then_some(RATE_LIMIT_COOLDOWN))
            .and_then(|delay| now.checked_add(delay))
        else {
            return error;
        };
        if grouped {
            match tokio::time::timeout(
                Duration::from_secs(1),
                self.quota
                    .record_group_rejection(account, model.as_str(), now, until),
            )
            .await
            {
                Ok(Ok(true)) => return error,
                Ok(Ok(false)) => {}
                _ => tracing::warn!("Antigravity 额度组反馈未能保存，按目标模型冷却"),
            }
        }
        let write = self
            .cooldowns
            .put_scoped_if_later(ProviderScopedCooldown::new(
                account.id().clone(),
                account.revision(),
                ProviderCooldownScope::upstream_model(model.clone()),
                until,
            ));
        if !matches!(
            tokio::time::timeout(Duration::from_millis(100), write).await,
            Ok(Ok(_))
        ) {
            tracing::warn!("Antigravity 模型冷却未能写入共享状态");
        }
        error
    }
}
