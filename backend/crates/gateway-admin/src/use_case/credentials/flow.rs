//! 已冻结 Provider 的凭据工作流；Admin 保持事务、审计与发布的唯一所有权

use std::sync::Arc;

use gateway_core::runtime::SnapshotControl;

use crate::{
    model::{
        AdminError,
        provider_credentials::{
            AuthorizationCommitResult, AuthorizationCompletionResult, AuthorizationReceiptKey,
            AuthorizationStarted, AuthorizationVerification, AuthorizationVerificationOutcome,
            AuthorizationVerificationResult, CompleteAuthorization, CredentialChange,
            CredentialDeletion, CredentialDeletionResult, CredentialImportCommit,
            CredentialImportResult, CredentialMutationResult, ImportCredentials,
            PrepareCredentialImport, PrepareCredentialRotation, RotateCredential,
            StartAuthorization,
        },
    },
    ports::{
        provider::{AccountFactsChange, ProviderAdmin},
        store::AccountStore,
    },
};

use super::super::{
    commit_authorization, commit_credential_rotation, delete_credentials, map_provider_error,
    map_store_error, notify_account_facts_changed, observe_account_quotas, pending_authorization,
    publish_committed, publish_credentials_and_observe_quota, required_credential,
    validate_authorization_commit, validate_prepared_import, validate_prepared_rotation,
};

pub struct ProviderCredentials {
    provider: Arc<dyn ProviderAdmin>,
    accounts: Arc<dyn AccountStore>,
    proxies: Arc<dyn crate::ports::proxy::ProxyStore>,
    snapshot: Arc<dyn SnapshotControl>,
    upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
}

impl ProviderCredentials {
    #[must_use]
    pub(crate) fn new(
        provider: Arc<dyn ProviderAdmin>,
        accounts: Arc<dyn AccountStore>,
        proxies: Arc<dyn crate::ports::proxy::ProxyStore>,
        snapshot: Arc<dyn SnapshotControl>,
        upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    ) -> Self {
        Self {
            provider,
            accounts,
            proxies,
            snapshot,
            upstream_info,
        }
    }
    pub async fn import_document(
        &self,
        command: ImportCredentials,
    ) -> Result<CredentialImportResult, AdminError> {
        let context = command.context;
        let proxy_reservation = super::super::import_proxy_binding(
            self.proxies.as_ref(),
            command.outbound_proxy_id.as_deref(),
        )
        .await?;
        let outbound_proxy = proxy_reservation
            .as_ref()
            .map(|reservation| reservation.binding.clone());
        let prepared = self
            .provider
            .prepare_import(PrepareCredentialImport {
                default_outbound_proxy: outbound_proxy
                    .as_ref()
                    .map(|binding| binding.proxy.clone()),
                document: command.document,
            })
            .await
            .map_err(|error| map_provider_error(error, "provider credential import"))?;
        validate_prepared_import(
            self.provider.provider_kind(),
            &prepared,
            "provider credential import",
        )?;
        let result = self
            .accounts
            .commit_credential_import(
                CredentialImportCommit {
                    outbound_proxy,
                    prepared,
                    settings: command.settings,
                },
                &context,
            )
            .await
            .map_err(|error| map_store_error(error, "provider credential import"))?;
        drop(proxy_reservation);
        publish_credentials_and_observe_quota(
            self.upstream_info.as_ref(),
            &self.provider,
            &self.accounts,
            self.snapshot.as_ref(),
            result.config_revision,
            AccountFactsChange {
                ids: &result.credential_ids,
                created_ids: &result.created_ids,
            },
            &context.request_id,
        )
        .await?;
        Ok(result)
    }

    pub async fn start_authorization(
        &self,
        command: StartAuthorization,
    ) -> Result<AuthorizationStarted, AdminError> {
        let pending = pending_authorization(
            self.accounts.as_ref(),
            self.proxies.as_ref(),
            self.provider.provider_kind(),
            &command,
            "provider credential",
        )
        .await?;
        self.provider
            .start_authorization(pending)
            .await
            .map_err(|error| map_provider_error(error, "provider authorization"))
    }

    pub async fn rotate(
        &self,
        command: RotateCredential,
    ) -> Result<CredentialMutationResult, AdminError> {
        let context = command.mutation.context;
        let account_id = command.mutation.account_id;
        if command
            .settings
            .as_ref()
            .is_some_and(|settings| settings.account_id != account_id.as_str())
        {
            return Err(AdminError::invalid("凭据和账号设置的目标不一致"));
        }
        let disable_account = command
            .settings
            .as_ref()
            .is_some_and(|settings| !settings.enabled);
        let details = required_credential(
            self.accounts.as_ref(),
            self.provider.provider_kind(),
            &account_id,
            "provider credential rotation",
        )
        .await?;
        let account = details.credential;
        let prepared = self
            .provider
            .prepare_rotation(PrepareCredentialRotation {
                account: account.clone(),
                provider_material: command.provider_material,
            })
            .await
            .map_err(|error| map_provider_error(error, "provider credential rotation"))?;
        validate_prepared_rotation(&account, &prepared, "provider credential rotation")?;
        let result = commit_credential_rotation(
            self.accounts.as_ref(),
            prepared,
            command.settings,
            &context,
            "provider credential rotation",
        )
        .await?;
        if disable_account {
            super::super::notify_account_unavailable(
                self.upstream_info.as_deref(),
                self.provider.as_ref(),
                &account_id,
            )
            .await;
        }
        super::super::notify_account_facts_changed(
            self.upstream_info.as_deref(),
            self.provider.as_ref(),
            AccountFactsChange::updated(std::slice::from_ref(&result.account_id)),
        )
        .await;
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        Ok(result)
    }

    pub async fn delete(
        &self,
        command: CredentialDeletion,
    ) -> Result<CredentialDeletionResult, AdminError> {
        let result = delete_credentials(
            self.upstream_info.as_deref(),
            self.accounts.as_ref(),
            self.provider.as_ref(),
            command,
            "provider credential",
        )
        .await?;
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        Ok(result)
    }
}

impl super::CredentialsService {
    pub async fn complete_authorization(
        &self,
        kind: &gateway_core::routing::ProviderKind,
        mut command: CompleteAuthorization,
    ) -> Result<AuthorizationCompletionResult, AdminError> {
        let context = command.context.clone();
        let key = AuthorizationReceiptKey::new(kind.clone(), &command.flow_id, &context)?;
        let scope = self.for_provider(kind)?;
        let provider = &scope.provider;
        if let Some(result) = self
            .accounts
            .authorization_receipt(&key)
            .await
            .map_err(|error| map_store_error(error, "authorization receipt"))?
        {
            publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
            let verification = self
                .check_authorization_verification(
                    provider,
                    &result.account_id,
                    &context.request_id,
                    None,
                )
                .await;
            return Ok(AuthorizationCompletionResult {
                config_revision: result.config_revision,
                account_id: result.account_id,
                credential_revision: result.credential_revision,
                verification,
            });
        }
        let settings = command.settings.take();
        let prepared = provider
            .complete_authorization(command)
            .await
            .map_err(|error| map_provider_error(error, "provider authorization"))?;
        let prepared =
            validate_authorization_commit(kind, &context, prepared, "provider authorization")
                .await?;
        let result = commit_authorization(
            self.accounts.as_ref(),
            prepared,
            key,
            settings,
            &context,
            "provider authorization",
        )
        .await?;
        let result = self
            .publish_authorization(provider, result, &context.request_id)
            .await?;
        Ok(result)
    }

    pub async fn verify_authorization(
        &self,
        account_id: &gateway_core::account::ProviderAccountId,
    ) -> Result<AuthorizationVerificationResult, AdminError> {
        let account = self
            .accounts
            .load_account_record(account_id)
            .await
            .map_err(|error| map_store_error(error, "provider account"))?
            .ok_or_else(|| AdminError::not_found("服务商账号不存在"))?;
        let scope = self.for_provider(&account.provider_kind)?;
        match scope
            .provider
            .verify_authorization(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider authorization verification"))?
        {
            AuthorizationVerificationOutcome::Verified
            | AuthorizationVerificationOutcome::Skipped => {
                notify_account_facts_changed(
                    self.upstream_info.as_deref(),
                    scope.provider.as_ref(),
                    AccountFactsChange::updated(std::slice::from_ref(account_id)),
                )
                .await;
                Ok(AuthorizationVerificationResult {
                    account_id: account_id.clone(),
                    verified: true,
                    verification: None,
                })
            }
            AuthorizationVerificationOutcome::Required(verification) => {
                Ok(AuthorizationVerificationResult {
                    account_id: account_id.clone(),
                    verified: false,
                    verification: Some(verification),
                })
            }
        }
    }

    async fn publish_authorization(
        &self,
        provider: &Arc<dyn ProviderAdmin>,
        outcome: AuthorizationCommitResult,
        request_id: &str,
    ) -> Result<AuthorizationCompletionResult, AdminError> {
        let result = outcome.result;
        let ids = std::slice::from_ref(&result.account_id);
        let created_ids = (outcome.change == Some(CredentialChange::Created))
            .then(|| result.account_id.clone())
            .into_iter()
            .collect();
        let change = outcome.change.map(|_| AccountFactsChange {
            ids,
            created_ids: &created_ids,
        });
        if let Some(change) = change {
            notify_account_facts_changed(self.upstream_info.as_deref(), provider.as_ref(), change)
                .await;
        }
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        let verification = self
            .check_authorization_verification(provider, &result.account_id, request_id, change)
            .await;
        Ok(AuthorizationCompletionResult {
            config_revision: result.config_revision,
            account_id: result.account_id,
            credential_revision: result.credential_revision,
            verification,
        })
    }

    async fn check_authorization_verification(
        &self,
        provider: &Arc<dyn ProviderAdmin>,
        account_id: &gateway_core::account::ProviderAccountId,
        request_id: &str,
        change: Option<AccountFactsChange<'_>>,
    ) -> Option<AuthorizationVerification> {
        // 授权完成后的探测遵循服务商策略，显式验证由管理员单独触发
        let facts =
            change.unwrap_or_else(|| AccountFactsChange::updated(std::slice::from_ref(account_id)));
        if !provider
            .quota_observation_targets(facts)
            .await
            .contains(account_id)
        {
            return None;
        }
        match provider.verify_authorization(account_id).await {
            Ok(AuthorizationVerificationOutcome::Verified) => None,
            Ok(AuthorizationVerificationOutcome::Required(verification)) => Some(verification),
            Ok(AuthorizationVerificationOutcome::Skipped) => {
                if let Some(change) = change {
                    observe_account_quotas(
                        self.upstream_info.as_ref(),
                        provider,
                        &self.accounts,
                        change,
                        request_id,
                    );
                }
                None
            }
            Err(error) => {
                // 凭据已提交，验证或额度同步失败不回滚授权结果
                tracing::warn!(
                    request_id,
                    provider = %provider.provider_kind().as_str(),
                    account_id = %account_id.as_str(),
                    verification_error = ?error.kind(),
                    "post-authorization verification check failed"
                );
                None
            }
        }
    }
}
