//! 资源服务的明确拒绝更新账号访问状态，普通授权失败只触发 AT 续期
//! OAuth 账号的封禁与待验证属于健康标记，与生成路径共用开关并保留已有同类标记

use crate::transport::{
    AccountRejection, account_rejection,
    health::{AccountHealthFailure, HealthMarkGate, mark_health},
};
use gateway_core::{
    account::{
        AccountErrorReason, AccountStateChange, CredentialState, ProviderAccount,
        ProviderAccountStore,
    },
    error::{ProviderError, ProviderErrorKind, StoreError},
    upstream::UpstreamSendState,
};
use std::time::{Duration, SystemTime};

pub(crate) async fn record_account_failure(
    accounts: &dyn ProviderAccountStore,
    gate: &HealthMarkGate,
    account: &ProviderAccount,
    error: &ProviderError,
) {
    if error.send_state() != UpstreamSendState::Sent {
        return;
    }
    let rejection = account_rejection(error);
    if account.authentication_kind() == "oauth"
        && let Some(rejection) = rejection
    {
        let (reason, message) = match rejection {
            AccountRejection::VerificationRequired => (
                AccountErrorReason::AccountUnverified,
                "Google 要求验证账号，完成验证后恢复账号状态",
            ),
            AccountRejection::Banned => (AccountErrorReason::AccountBanned, "Google 已停用账号"),
        };
        // 同类标记已在位时保留原文案、验证链接和标记时间，复检退避按原标记计算
        if account.last_error_reason() == Some(reason)
            && reason.antigravity_health_state() == Some(account.credential_state())
        {
            return;
        }
        let health = AccountHealthFailure {
            reason,
            message: message.into(),
        };
        mark_health(accounts, gate, account, health, SystemTime::now()).await;
        return;
    }
    let state = match rejection {
        Some(AccountRejection::VerificationRequired) => Some((
            CredentialState::Invalid,
            AccountErrorReason::AccountUnverified,
            "Google 要求验证账号，完成验证后恢复账号状态",
        )),
        Some(AccountRejection::Banned) => Some((
            CredentialState::Banned,
            AccountErrorReason::AccountBanned,
            "Google 已停用账号",
        )),
        None if error.kind() == ProviderErrorKind::Unauthorized
            && account.authentication_kind() == super::api_key::API_KEY =>
        {
            Some((
                CredentialState::Invalid,
                AccountErrorReason::CredentialInvalid,
                "上游拒绝 API Key",
            ))
        }
        None => None,
    };
    let feedback = async {
        if let Some((credential_state, error_reason, message)) = state {
            accounts
                .apply_state_change(AccountStateChange {
                    account_id: account.id().clone(),
                    expected_revision: account.revision(),
                    credential_state,
                    observed_at: SystemTime::now(),
                    error_reason: Some(error_reason),
                    message: Some(message.into()),
                })
                .await?;
        } else if error.kind() == ProviderErrorKind::Unauthorized {
            // 资源服务拒绝 AT 不能证明 RT 失效，续期由 OAuth worker 负责
            accounts
                .expire_access_token(account, SystemTime::now())
                .await?;
        }
        Ok::<_, StoreError>(())
    };
    if !matches!(
        tokio::time::timeout(Duration::from_millis(100), feedback).await,
        Ok(Ok(()))
    ) {
        tracing::warn!("Antigravity 账号失败反馈未能写入共享状态");
    }
}
