//! 手动刷新按容量和账号依次取得租约，交换后随更新命令交给提交方

use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gateway_core::account::{CredentialState, LoadedCredential, ProviderAccount};
use gateway_core::provider_ports::{
    ProviderLeaseAcquisition, ProviderLeaseRequest, ProviderRefreshCapacityRequest,
    ProviderRefreshLeaseRequest,
};
use secrecy::{ExposeSecret, SecretString};

use super::{
    CodexCredentialAdmin, CodexCredentialAdminError, CodexCredentialAdminService,
    OAuthAuthorization, PROVIDER_NAME, PreparedCodexCredentialRotation, ProviderRefreshGuards,
    RtProfilePolicy, map_refresh_failure, verify_replacement_claims,
};
use crate::credential::codec::CodexCredentialCodec;
use crate::credential::recovery_log::CodexOAuthRecoveryOperation;
use crate::credential::repository::{CodexCredentialRepository, CredentialRepositoryError};
use crate::credential::token_client::{RefreshFailure, TokenPair};
use crate::credential::types::{
    CodexOAuthSecret, decode_jwt_payload, parse_access_token_expiration,
};

enum ExistingRefresh<'a> {
    Stored(&'a CodexCredentialRepository),
    Replacement(&'a str),
}

impl CodexCredentialAdminService {
    /// 调用方必须在取得租约后重新读取凭据，并让租约覆盖交换与提交
    pub(crate) async fn acquire_refresh_guards(
        &self,
        account: &ProviderAccount,
    ) -> Result<ProviderRefreshGuards, CodexCredentialAdminError> {
        let account_id = account.id();
        let expected_revision = account.revision();
        let policy = self
            .runtime_policy
            .load_refresh_policy()
            .await
            .map_err(|_| CodexCredentialAdminError::RefreshUnavailable)?;
        let capacity_guard = match self
            .leases
            .try_acquire(ProviderLeaseRequest::RefreshCapacity(
                ProviderRefreshCapacityRequest::new(policy.concurrency()),
            ))
            .await
            .map_err(|_| CodexCredentialAdminError::RefreshUnavailable)?
        {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Err(CodexCredentialAdminError::RefreshLeaseUnavailable);
            }
        };
        let account_guard = match self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(account_id.clone(), expected_revision),
            ))
            .await
            .map_err(|_| CodexCredentialAdminError::RefreshUnavailable)?
        {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Err(CodexCredentialAdminError::RefreshLeaseUnavailable);
            }
        };
        Ok(ProviderRefreshGuards {
            _capacity: capacity_guard,
            _account: account_guard,
        })
    }

    /// 刷新已保存的 RT；成功轮换由 App 在同一 revision/audit 事务中提交
    pub(crate) async fn manual_refresh(
        &self,
        current: LoadedCredential,
        guards: ProviderRefreshGuards,
        repository: &CodexCredentialRepository,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        self.refresh_existing(
            current,
            guards,
            ExistingRefresh::Stored(repository),
            RtProfilePolicy::MatchWorkspaceAndPlan,
        )
        .await
    }

    pub(crate) async fn replace_refresh_token(
        &self,
        current: LoadedCredential,
        guards: ProviderRefreshGuards,
        provided: &str,
        profile_policy: RtProfilePolicy,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        if current.account.outbound_proxy().is_none()
            || current.account.email().is_none()
            || current.account.upstream_user_id().is_none()
            || current.account.upstream_account_id().is_none()
            || (matches!(
                profile_policy,
                RtProfilePolicy::MatchWorkspaceAndPlan | RtProfilePolicy::UpdateWorkspaceAndPlan
            ) && current.account.plan_type().is_none())
        {
            return Err(CodexCredentialAdminError::InvalidCredential);
        }
        self.refresh_existing(
            current,
            guards,
            ExistingRefresh::Replacement(provided),
            profile_policy,
        )
        .await
    }

    async fn refresh_existing(
        &self,
        current: LoadedCredential,
        guards: ProviderRefreshGuards,
        source: ExistingRefresh<'_>,
        profile_policy: RtProfilePolicy,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        let account_id = current.account.id().clone();
        if current.account.provider().as_str() != PROVIDER_NAME {
            return Err(CodexCredentialAdminError::NotFound);
        }
        let runtime = CodexCredentialCodec::decode(&current.credential)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let oauth = runtime
            .authentication
            .oauth()
            .ok_or(CodexCredentialAdminError::MissingRefreshToken)?;
        let supplied = match &source {
            ExistingRefresh::Stored(_) => None,
            ExistingRefresh::Replacement(token) => Some(*token),
        };
        let refresh_token = supplied
            .or_else(|| {
                oauth
                    .refresh_token
                    .as_ref()
                    .map(|token| token.expose_secret())
            })
            .ok_or(CodexCredentialAdminError::MissingRefreshToken)?;
        let original_subject = if supplied.is_some() {
            let original = oauth.id_token.as_ref().unwrap_or(&oauth.access_token);
            let claims = decode_jwt_payload::<serde_json::Value>(original.expose_secret())
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
            Some(
                claims["sub"]
                    .as_str()
                    .filter(|subject| !subject.trim().is_empty())
                    .ok_or(CodexCredentialAdminError::InvalidCredential)?
                    .to_owned(),
            )
        } else {
            None
        };
        let tokens = match source {
            ExistingRefresh::Stored(repository) => {
                self.refresh_saved_credential(repository, &current.account, refresh_token)
                    .await?
            }
            ExistingRefresh::Replacement(_) => self
                .refresher
                .refresh_with_proxy(
                    refresh_token,
                    crate::credential::egress::dial_proxy(&current.account),
                )
                .await
                .map_err(map_supplied_refresh_failure)?,
        };
        let native_refresh_plan = if supplied.is_none() {
            crate::credential::refresh::verified_refresh_plan(&current.account, oauth, &tokens)
        } else {
            None
        };
        let mut replacement_profile = None;
        if let Some(subject) = original_subject {
            let verified = |token: Option<&str>, require_email| {
                verify_replacement_claims(
                    &current.account,
                    token.ok_or(CodexCredentialAdminError::InvalidCredential)?,
                    &subject,
                    require_email,
                    profile_policy,
                )
            };
            let access = verified(tokens.access_token.as_deref(), false)?;
            let mut identity = verified(tokens.id_token.as_deref(), true)?;
            if access.chatgpt_account_id != identity.chatgpt_account_id {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
            let workspace_changed =
                current.account.upstream_account_id() != identity.chatgpt_account_id.as_deref();
            if profile_policy == RtProfilePolicy::UpdateWorkspaceAndPlan
                || (profile_policy == RtProfilePolicy::UpdateProfileOnWorkspaceChange
                    && workspace_changed)
            {
                if access.chatgpt_plan_type != identity.chatgpt_plan_type {
                    return Err(CodexCredentialAdminError::InvalidCredential);
                }
                let original_plan = current.account.plan_type();
                let same_plan = original_plan
                    .zip(identity.chatgpt_plan_type.as_deref())
                    .is_some_and(|(old, new)| old.eq_ignore_ascii_case(new));
                if workspace_changed || !same_plan {
                    identity.email = current.account.email().map(str::to_owned);
                    if same_plan {
                        identity.chatgpt_plan_type = original_plan.map(str::to_owned);
                    }
                    replacement_profile = Some(identity);
                }
            }
            if tokens.refresh_token.as_ref().is_some_and(|rt| {
                rt.is_empty() || rt.len() > 32768 || !rt.bytes().all(|byte| byte.is_ascii_graphic())
            }) {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
        }
        let access_token_expires_at = match tokens.access_token.as_deref() {
            Some(access_token) => parse_access_token_expiration(access_token),
            None => current
                .account
                .access_token_expires_at()
                .map(DateTime::<Utc>::from),
        };
        let secret = CodexOAuthSecret {
            access_token: tokens
                .access_token
                .map(SecretString::from)
                .unwrap_or_else(|| oauth.access_token.clone()),
            refresh_token: tokens
                .refresh_token
                .map(SecretString::from)
                .or_else(|| supplied.map(SecretString::from))
                .or_else(|| oauth.refresh_token.clone()),
            id_token: tokens
                .id_token
                .map(SecretString::from)
                .or_else(|| oauth.id_token.clone()),
        };
        if supplied.is_none() {
            Self::record_recovery_log(
                CodexOAuthRecoveryOperation::ManualRefresh,
                Some(account_id.as_str()),
                &secret,
            );
        }
        // 正常预刷新由 worker 读取当时的 runtime policy 动态判断；这里仅清除
        // 之前瞬态失败留下的 retry-not-before
        let next_refresh_at = None;
        let authorization = match replacement_profile {
            Some(metadata) => {
                let data = CodexCredentialCodec::decode_complete(&current.credential)
                    .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
                let existing = data
                    .oauth()
                    .ok_or(CodexCredentialAdminError::InvalidCredential)?;
                Some(OAuthAuthorization {
                    metadata,
                    client_id: existing.client_id.clone(),
                    scopes: existing.scopes.clone(),
                })
            }
            None => None,
        };
        let mut prepared = CodexCredentialAdmin.prepare_oauth_rotation(
            current,
            secret,
            authorization,
            access_token_expires_at,
            next_refresh_at,
        )?;
        prepared.credential = prepared
            .credential
            .with_native_refresh_plan(native_refresh_plan);
        prepared.refresh_guards = Some(guards);
        Ok(prepared)
    }

    async fn refresh_saved_credential(
        &self,
        repository: &CodexCredentialRepository,
        account: &ProviderAccount,
        refresh_token: &str,
    ) -> Result<TokenPair, CodexCredentialAdminError> {
        let observed_at = SystemTime::now();
        let result = crate::credential::refresh::refresh_stored_token(
            repository,
            self.refresher.as_ref(),
            self.diagnostics.as_ref(),
            account,
            refresh_token,
            "manual_refresh",
        )
        .await
        .map_err(map_refresh_repository_error)?;
        let failure = match result {
            Ok(tokens) => return Ok(tokens),
            Err(failure) => failure,
        };
        let terminal = match &failure {
            RefreshFailure::InvalidGrant { .. }
                if !matches!(
                    account.credential_state(),
                    CredentialState::Banned | CredentialState::Invalid
                ) =>
            {
                Some(CredentialState::Expired)
            }
            RefreshFailure::Banned { .. } => Some(CredentialState::Banned),
            _ => None,
        };
        if let Some(state) = terminal {
            repository
                .apply_terminal_refresh_state(account, state, observed_at, failure.message())
                .await
                .map_err(map_refresh_repository_error)?;
        }
        Err(map_refresh_failure(failure))
    }
}

fn map_refresh_repository_error(error: CredentialRepositoryError) -> CodexCredentialAdminError {
    match error {
        CredentialRepositoryError::RevisionConflict(_) => {
            CodexCredentialAdminError::RefreshCredentialChanged
        }
        _ => CodexCredentialAdminError::RefreshUnavailable,
    }
}

fn map_supplied_refresh_failure(error: RefreshFailure) -> CodexCredentialAdminError {
    if let Some(upstream) = error.upstream()
        && upstream.status() == reqwest::StatusCode::UNAUTHORIZED.as_u16()
    {
        return CodexCredentialAdminError::RefreshUpstream {
            status: upstream.status(),
            code: upstream.code().map(str::to_owned),
            message: error.message().map(str::to_owned),
        };
    }
    map_refresh_failure(error)
}
