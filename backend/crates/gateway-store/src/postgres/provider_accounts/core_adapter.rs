//! Core `ProviderAccountStore` 端口适配与 core 投影映射
use std::{collections::BTreeMap, time::SystemTime};

use super::*;
use crate::core_store_error;
use gateway_core::account::{
    AutomaticRefreshCommit, AutomaticRefreshOutcome, DeferAccountRefresh, OAuthAccessTokenRejected,
    OAuthAccessTokenRejectedOutcome, SessionDataRevision, UpstreamConnection, state_rank,
};
use gateway_core::provider_ports::provider_refresh_backoff_at;
fn loaded_credential_from_record(
    record: ProviderAccountRecord,
) -> Result<LoadedCredential, CoreStoreError> {
    Ok(LoadedCredential {
        account: core_account_from_summary(record.summary)?,
        credential: PlaintextCredential::new(record.provider_credentials_json.fields().clone()),
    })
}

impl PgProviderAccountRepository {
    async fn committed_credential_revision(
        &self,
        account_id: &str,
        next: i64,
    ) -> Result<CoreCredentialRevision, CoreStoreError> {
        let revision =
            Revision::new(to_u64(next).map_err(core_store_error)?).map_err(core_store_error)?;
        self.advance_protection_revision(account_id, revision).await;
        CoreCredentialRevision::new(revision.get())
            .map_err(|e| CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, e))
    }
}

#[async_trait]
impl ProviderAccountStore for PgProviderAccountRepository {
    async fn planned_weekly_resets(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<BTreeMap<CoreProviderAccountId, SystemTime>, CoreStoreError> {
        self.load_planned_weekly_resets(accounts).await
    }

    async fn load_quota_warmup_state(
        &self,
        account: &CoreProviderAccount,
    ) -> Result<Option<gateway_core::account::QuotaWarmupState>, CoreStoreError> {
        self.load_warmup_state(account)
            .await
            .map_err(core_store_error)
    }

    async fn compare_and_swap_quota_warmup_state(
        &self,
        update: gateway_core::account::QuotaWarmupStateUpdate<'_>,
    ) -> Result<bool, CoreStoreError> {
        self.write_warmup_state(update)
            .await
            .map_err(core_store_error)
    }

    async fn load_account_catalogs(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<gateway_core::account::StoredAccountCatalog>, CoreStoreError> {
        self.load_model_catalogs(provider).await
    }

    async fn save_account_catalog(
        &self,
        observation: &gateway_core::account::AccountCatalogObservation,
        document: &[u8],
    ) -> Result<bool, CoreStoreError> {
        self.save_model_catalog(observation, document).await
    }

    async fn create_account(&self, account: CoreNewProviderAccount) -> Result<(), CoreStoreError> {
        if account.account.revision().get() != 1 {
            return Err(CoreStoreError::new(CoreStoreErrorKind::InvalidData));
        }
        let credential = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(account.credential.into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        self.insert_provider_account(NewProviderAccount {
            preserve_catalog_etag: None,
            outbound_proxy: account.account.outbound_proxy().cloned(),
            id: account.account.id().as_str().to_owned(),
            provider_kind: account.account.provider().as_str().to_owned(),
            name: account.account.name().to_owned(),
            email: account.account.email().map(str::to_owned),
            upstream_user_id: account.account.upstream_user_id().map(str::to_owned),
            upstream_account_id: account.account.upstream_account_id().map(str::to_owned),
            plan_type: account.account.plan_type().map(str::to_owned),
            authentication_kind: account.account.authentication_kind().to_owned(),
            provider_credentials_json: credential,
            has_refresh_token: account.account.has_refresh_token(),
            access_token_expires_at: account
                .account
                .access_token_expires_at()
                .map(DateTime::<Utc>::from),
            next_refresh_at: account.account.next_refresh_at().map(DateTime::<Utc>::from),
            enabled: account.account.enabled(),
            concurrency_limit: account.account.concurrency_limit(),
            weight: account.account.weight(),
            model_access: Some(
                account
                    .model_access
                    .unwrap_or_else(|| account.account.model_access().clone()),
            ),
            credential_state: account.account.credential_state(),
            credential_observed_at: Utc::now(),
        })
        .await
        .map_err(core_store_error)
    }

    async fn get_account(
        &self,
        account: &CoreProviderAccountId,
    ) -> Result<Option<CoreProviderAccount>, CoreStoreError> {
        self.load_provider_account(account.as_str())
            .await
            .map_err(core_store_error)?
            .map(|record| core_account_from_summary(record.summary))
            .transpose()
    }

    async fn list_accounts(&self) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.list_provider_accounts(None, true)
            .await
            .map_err(core_store_error)?
            .into_iter()
            .map(core_account_from_summary)
            .collect()
    }

    async fn list_for_provider(
        &self,
        provider: &ProviderKind,
        include_disabled: bool,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.list_provider_accounts(Some(provider.as_str()), include_disabled)
            .await
            .map_err(core_store_error)?
            .into_iter()
            .map(core_account_from_summary)
            .collect()
    }

    async fn list_catalog_candidates(
        &self,
        provider: &ProviderKind,
        accounts: &[CoreProviderAccountId],
        omissions: &gateway_core::account::AccountCatalogOmissions,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        let ids = accounts
            .iter()
            .map(CoreProviderAccountId::as_str)
            .collect::<Vec<_>>();
        self.list_provider_account_summaries(
            Some(provider.as_str()),
            false,
            Some(&ids),
            Some(omissions),
        )
        .await
        .map_err(core_store_error)?
        .into_iter()
        .map(core_account_from_summary)
        .collect()
    }

    async fn list_for_provider_accounts(
        &self,
        provider: &ProviderKind,
        account_ids: &[CoreProviderAccountId],
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        if account_ids.is_empty() {
            return Ok(Vec::new());
        }
        let account_ids = account_ids
            .iter()
            .map(CoreProviderAccountId::as_str)
            .collect::<Vec<_>>();
        self.list_provider_account_summaries(
            Some(provider.as_str()),
            false,
            Some(&account_ids),
            None,
        )
        .await
        .map_err(core_store_error)?
        .into_iter()
        .map(core_account_from_summary)
        .collect()
    }

    async fn list_refresh_candidates(
        &self,
        query: CoreProviderRefreshQuery,
    ) -> Result<Vec<LoadedCredential>, CoreStoreError> {
        let excluded_account_ids = query
            .excluded_account_ids()
            .iter()
            .map(|account_id| account_id.as_str())
            .collect::<Vec<_>>();
        let rows = sqlx::query(REFRESH_CANDIDATES_SELECT)
            .bind(query.provider().as_str())
            .bind(DateTime::<Utc>::from(query.refresh_due_before()))
            .bind(DateTime::<Utc>::from(query.force_due_before()))
            .bind(DateTime::<Utc>::from(query.observed_at()))
            .bind(excluded_account_ids)
            .bind(i64::from(query.limit().get()))
            .fetch_all(&self.pool)
            .await
            .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        rows.into_iter()
            .map(account_record_from_row)
            .map(|record| {
                record
                    .map_err(core_store_error)
                    .and_then(loaded_credential_from_record)
            })
            .collect()
    }

    async fn load_credential(
        &self,
        account: &CoreProviderAccountId,
        expected_revision: CoreCredentialRevision,
    ) -> Result<LoadedCredential, CoreStoreError> {
        let loaded = self.load_current_credential(account).await?;
        if loaded.account.revision().get() != expected_revision.get() {
            return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
        }
        Ok(loaded)
    }

    async fn load_current_credential(
        &self,
        account: &CoreProviderAccountId,
    ) -> Result<LoadedCredential, CoreStoreError> {
        let record = self
            .load_provider_account(account.as_str())
            .await
            .map_err(core_store_error)?
            .ok_or_else(|| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
        loaded_credential_from_record(record)
    }

    async fn compare_and_swap_credential(
        &self,
        update: CredentialCasUpdate,
    ) -> Result<CredentialCasOutcome, CoreStoreError> {
        let preserve_credential_errors = update.preserves_credential_errors();
        let CredentialCasUpdateParts {
            account_id,
            expected_revision,
            profile,
            preserve_profile,
            preserve_catalog_etag,
            preserve_access_token_expiry,
            credential,
            has_refresh_token,
            access_token_expires_at,
            next_refresh_at,
            account_state,
            native_refresh_plan,
        } = update.into_parts();
        if profile.account_id != account_id {
            return Err(CoreStoreError::new(CoreStoreErrorKind::InvalidData));
        }
        let account_id = account_id.as_str().to_owned();
        let credentials = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(credential.into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        let credential_state = account_state
            .as_ref()
            .map(|state| state.credential_state.as_str());
        let credential_observed_at = account_state
            .as_ref()
            .map(|state| DateTime::<Utc>::from(state.observed_at));
        let error_reason = account_state
            .as_ref()
            .and_then(|state| state.error_reason.map(AccountErrorReason::as_str));
        let message = account_state
            .as_ref()
            .and_then(|state| state.message.as_deref());
        let previous = to_i64(expected_revision.get()).map_err(core_store_error)?;
        let update = sqlx::query_scalar::<_, i64>(
            "with rotated as (
             update provider_accounts
             set name = case when $14 then name else $3 end,
                 email = case when $14 then email else $4 end,
                 plan_type = case when $14 then plan_type else $5 end,
                 quota_warmup_state = case when $14 then quota_warmup_state else '{}'::jsonb end,
                 quota_warmup_revision = quota_warmup_revision + 1,
                 provider_quota_json = case when $14 then provider_quota_json else null end,
                 quota_paused = case when $14 then quota_paused else false end,
                 quota_observed_at = case when $14 then quota_observed_at else null end,
                 provider_credentials_json = $6,
                 credential_revision = credential_revision + 1,
                 has_refresh_token = $7,
                 access_token_expires_at = case when $15 then access_token_expires_at else $8 end,
                 next_refresh_at = $9,
                 credential_state = case
                   when $10::text is not null and not ($17::boolean and (
                     credential_state in ('expired', 'invalid', 'banned')
                     or last_error_reason is not distinct from 'account_banned'
                   ))
                   then $10 else credential_state end,
                 credential_observed_at = case
                   when $10::text is not null and not ($17::boolean and (
                     credential_state in ('expired', 'invalid', 'banned')
                     or last_error_reason is not distinct from 'account_banned'
                   ))
                   then $11 else credential_observed_at end,
                 last_error_reason = case
                   when $10::text is not null and not ($17::boolean and (
                     credential_state in ('expired', 'invalid', 'banned')
                     or last_error_reason is not distinct from 'account_banned'
                   ))
                   then $12 else last_error_reason end,
                 last_error_message = case
                   when $10::text is not null and not ($17::boolean and (
                     credential_state in ('expired', 'invalid', 'banned')
                     or last_error_reason is not distinct from 'account_banned'
                   ))
                   then $13 else last_error_message end,
                 updated_at = greatest(now(), updated_at, $11)
             where id = $1 and credential_revision = $2
             returning id, credential_revision
             ), observed as (
                insert into provider_account_native_refresh_plans (account_id, credential_revision, plan_type, observed_at)
                select id, credential_revision, $16::text, clock_timestamp() from rotated where $16 is not null
                on conflict (account_id) do update set credential_revision = excluded.credential_revision,
                    plan_type = excluded.plan_type, observed_at = excluded.observed_at
             ) select credential_revision from rotated",
        )
        .bind(&account_id)
        .bind(previous)
        .bind(profile.name)
        .bind(profile.email)
        .bind(profile.plan_type)
        .bind(credentials.as_value())
        .bind(has_refresh_token)
        .bind(access_token_expires_at.map(DateTime::<Utc>::from))
        .bind(next_refresh_at.map(DateTime::<Utc>::from))
        .bind(credential_state)
        .bind(credential_observed_at)
        .bind(error_reason)
        .bind(message)
        .bind(preserve_profile)
        .bind(preserve_access_token_expiry)
        .bind(native_refresh_plan)
        .bind(preserve_credential_errors);
        let unavailable = |e| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, e);
        let next = if let Some(etag) = preserve_catalog_etag {
            let mut tx = self.pool.begin().await.map_err(unavailable)?;
            let next = update.fetch_optional(&mut *tx).await.map_err(unavailable)?;
            if let Some(next) = next {
                Self::carry_model_catalog(&mut tx, &account_id, previous, next, &etag)
                    .await
                    .map_err(unavailable)?;
            }
            tx.commit().await.map_err(unavailable)?;
            next
        } else {
            update
                .fetch_optional(&self.pool)
                .await
                .map_err(unavailable)?
        };
        match next {
            Some(next) => Ok(CredentialCasOutcome::Updated(
                self.committed_credential_revision(&account_id, next)
                    .await?,
            )),
            None => Ok(CredentialCasOutcome::Conflict),
        }
    }

    async fn compare_and_swap_session_data(
        &self,
        account: &CoreProviderAccount,
        credential: PlaintextCredential,
    ) -> Result<Option<SessionDataRevision>, CoreStoreError> {
        let credential = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(credential.into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        let previous = to_i64(account.revision().get()).map_err(core_store_error)?;
        let unavailable = |e| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, e);
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        let changed: Option<(i64, bool)> = sqlx::query_as(
            "update provider_accounts set provider_credentials_json=$3,
                 credential_revision=credential_revision+1, quota_warmup_revision=quota_warmup_revision+1,
                 updated_at=greatest(now(),updated_at)
             where id=$1 and credential_revision=$2
             returning credential_revision, plan_type is not distinct from $4",
        ).bind(account.id().as_str()).bind(previous).bind(credential.as_value()).bind(account.plan_type())
            .fetch_optional(&mut *tx).await.map_err(unavailable)?;
        let Some((next, same_plan)) = changed else {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(None);
        };
        if same_plan {
            // 先锁账号，再读取可能在等锁期间提交的目录，不重写正文、观测时间或 ETag
            sqlx::query("update provider_account_model_catalogs set credential_revision=$3
                where account_id=$1 and credential_revision=$2 and plan_type is not distinct from $4")
                .bind(account.id().as_str()).bind(previous).bind(next).bind(account.plan_type()).execute(&mut *tx).await.map_err(unavailable)?;
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(Some(SessionDataRevision {
            revision: self
                .committed_credential_revision(account.id().as_str(), next)
                .await?,
            same_plan,
        }))
    }

    async fn get_quotas(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<Vec<QuotaObservation>, CoreStoreError> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let account_ids = accounts
            .iter()
            .map(|account| account.as_str().to_owned())
            .collect::<Vec<_>>();
        let rows = sqlx::query(
            "select id, credential_revision, plan_type, provider_quota_json, quota_observed_at, \
                    quota_access_state, quota_evidence, quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_limit_window_minutes \
             from provider_accounts \
             where id = any($1) and quota_observed_at is not null",
        )
        .bind(account_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        rows.into_iter()
            .map(|row| {
                let account_id = row.try_get::<String, _>("id").map_err(|source| {
                    CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                })?;
                let revision = row
                    .try_get::<i64, _>("credential_revision")
                    .ok()
                    .and_then(|value| u64::try_from(value).ok())
                    .and_then(|value| CoreCredentialRevision::new(value).ok())
                    .ok_or_else(|| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
                let quota = row
                    .try_get::<Option<serde_json::Value>, _>("provider_quota_json")
                    .map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?
                    .and_then(|value| value.as_object().cloned())
                    .map(OpaqueProviderData::new)
                    .unwrap_or_else(|| OpaqueProviderData::new(serde_json::Map::new()));
                let observed_at = row
                    .try_get::<DateTime<Utc>, _>("quota_observed_at")
                    .map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?;
                let state = rows::quota_state_from_row(&row).map_err(core_store_error)?;
                Ok(QuotaObservation {
                    merge_base: None,
                    quota_pause: None,
                    expected_connection: None,
                    plan_type: row.try_get("plan_type").map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?,
                    account_id: CoreProviderAccountId::new(account_id).map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?,
                    expected_revision: revision,
                    quota,
                    observed_at: observed_at.into(),
                    state,
                })
            })
            .collect()
    }

    async fn compare_and_swap_quota(
        &self,
        observation: QuotaObservation,
    ) -> Result<QuotaWriteOutcome, CoreStoreError> {
        super::quota::write(self, observation).await
    }

    async fn get_quota_versions(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<Vec<gateway_core::account::QuotaObservationVersion>, CoreStoreError> {
        super::quota::versions(self, accounts).await
    }

    async fn accounts_used_since_quota(
        &self,
        snapshots: &[gateway_core::account::QuotaObservationVersion],
    ) -> Result<Vec<CoreProviderAccountId>, CoreStoreError> {
        super::quota::accounts_used_since_quota(self, snapshots).await
    }

    async fn apply_quota_access(
        &self,
        change: QuotaAccessChange,
    ) -> Result<QuotaWriteOutcome, CoreStoreError> {
        let updated = self
            .apply_provider_quota_access(
                change.account_id.as_str(),
                Revision::new(change.expected_revision.get()).map_err(core_store_error)?,
                change.state,
            )
            .await
            .map_err(core_store_error)?;
        Ok(if updated {
            QuotaWriteOutcome::Updated
        } else {
            QuotaWriteOutcome::Conflict
        })
    }

    async fn touch_quota_observation(
        &self,
        touch: QuotaObservationTouch,
    ) -> Result<QuotaWriteOutcome, CoreStoreError> {
        let updated = self
            .touch_provider_quota_observation(
                touch.account_id.as_str(),
                Revision::new(touch.expected_revision.get()).map_err(core_store_error)?,
                DateTime::<Utc>::from(touch.observed_at),
            )
            .await
            .map_err(core_store_error)?;
        Ok(if updated {
            QuotaWriteOutcome::Updated
        } else {
            QuotaWriteOutcome::Conflict
        })
    }

    async fn expire_access_token(
        &self,
        account: &CoreProviderAccount,
        observed_at: std::time::SystemTime,
    ) -> Result<bool, CoreStoreError> {
        let result = sqlx::query(
            "update provider_accounts
             set access_token_expires_at = least(access_token_expires_at, $3),
                 updated_at = greatest(now(), updated_at, $3)
             where id = $1 and credential_revision = $2
               and (credential_observed_at is null or credential_observed_at <= $3)",
        )
        .bind(account.id().as_str())
        .bind(to_i64(account.revision().get()).map_err(core_store_error)?)
        .bind(DateTime::<Utc>::from(observed_at))
        .execute(&self.pool)
        .await
        .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn apply_state_change(&self, change: AccountStateChange) -> Result<(), CoreStoreError> {
        let updated = self
            .apply_provider_account_state(ProviderAccountStateUpdate {
                account_id: change.account_id.as_str().to_owned(),
                expected_revision: Revision::new(change.expected_revision.get())
                    .map_err(core_store_error)?,
                credential_state: change.credential_state,
                credential_observed_at: DateTime::<Utc>::from(change.observed_at),
                error_reason: change.error_reason,
                message: change.message,
            })
            .await
            .map_err(core_store_error)?;
        if updated {
            Ok(())
        } else {
            Err(CoreStoreError::new(CoreStoreErrorKind::Conflict))
        }
    }

    async fn clear_antigravity_health(
        &self,
        account_id: &CoreProviderAccountId,
        expected_revision: CoreCredentialRevision,
        expected_reason: AccountErrorReason,
        observed_at: std::time::SystemTime,
    ) -> Result<bool, CoreStoreError> {
        let Some(expected_state) = expected_reason.antigravity_health_state() else {
            return Ok(false);
        };
        let cleared = sqlx::query(
            "update provider_accounts
             set credential_state = 'ready', last_error_reason = null, last_error_message = null,
                 credential_observed_at = $5, updated_at = greatest(now(), updated_at, $5)
             where id = $1 and credential_revision = $2 and credential_state = $3
               and last_error_reason = $4 and provider_kind = 'antigravity'
               and authentication_kind = 'oauth'
               and (credential_observed_at is null or credential_observed_at <= $5)",
        )
        .bind(account_id.as_str())
        .bind(to_i64(expected_revision.get()).map_err(core_store_error)?)
        .bind(expected_state.as_str())
        .bind(expected_reason.as_str())
        .bind(DateTime::<Utc>::from(observed_at))
        .execute(&self.pool)
        .await
        .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?
        .rows_affected()
            == 1;
        if cleared {
            self.notify_state_change();
            tracing::info!(
                account_id = account_id.as_str(),
                class = expected_reason.as_str(),
                "Antigravity account health cleared"
            );
        }
        Ok(cleared)
    }

    async fn apply_state_change_for_connection(
        &self,
        change: AccountStateChange,
        expected_connection: gateway_core::account::UpstreamConnection,
    ) -> Result<(), CoreStoreError> {
        if expected_connection.account_id != change.account_id
            || expected_connection.credential_revision != change.expected_revision
        {
            return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
        }
        let update = ProviderAccountStateUpdate {
            account_id: change.account_id.as_str().to_owned(),
            expected_revision: Revision::new(change.expected_revision.get())
                .map_err(core_store_error)?,
            credential_state: change.credential_state,
            credential_observed_at: DateTime::<Utc>::from(change.observed_at),
            error_reason: change.error_reason,
            message: change.message,
        };
        update.validate().map_err(core_store_error)?;
        let mut transaction =
            self.pool.begin().await.map_err(|source| {
                CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source)
            })?;
        // 先锁账号行，再用新语句读取代理投影，保证出口代理切换与状态写入互斥
        sqlx::query("select id from provider_accounts where id = $1 for update")
            .bind(&update.account_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        let row = sqlx::query(rows::ACCOUNT_SELECT)
            .bind(&update.account_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        let Some(row) = row else {
            return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
        };
        let current = core_account_from_summary(
            rows::account_record_from_row(row)
                .map_err(core_store_error)?
                .summary,
        )?;
        if gateway_core::account::UpstreamConnection::for_account(&current) != expected_connection {
            return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
        }
        let (updated, state_changed) = self
            .apply_provider_account_state_on(&mut *transaction, update)
            .await
            .map_err(core_store_error)?;
        if !updated {
            return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
        }
        transaction
            .commit()
            .await
            .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        if state_changed {
            self.notify_state_change();
        }
        Ok(())
    }

    async fn update_account(
        &self,
        update: CoreProviderAccountUpdate,
    ) -> Result<(), CoreStoreError> {
        let updated = self
            .update_provider_account(UpdateProviderAccount {
                id: update.account_id.as_str().to_owned(),
                name: update.name,
                email: update.email,
                plan_type: update.plan_type,
            })
            .await
            .map_err(core_store_error)?;
        require_core_update(updated)
    }

    async fn set_enabled(
        &self,
        account: &CoreProviderAccountId,
        enabled: bool,
    ) -> Result<(), CoreStoreError> {
        let updated = self
            .set_provider_account_enabled(account.as_str(), enabled)
            .await
            .map_err(core_store_error)?;
        require_core_update(updated)
    }

    async fn delete_account(&self, account: &CoreProviderAccountId) -> Result<(), CoreStoreError> {
        let deleted = self
            .delete_provider_account(account.as_str())
            .await
            .map_err(core_store_error)?;
        require_core_update(deleted)
    }
    async fn record_oauth_access_token_rejected(
        &self,
        rejected: OAuthAccessTokenRejected,
    ) -> Result<OAuthAccessTokenRejectedOutcome, CoreStoreError> {
        let account_id = rejected.account_id.as_str().to_owned();
        let expected_revision =
            to_i64(rejected.expected_revision.get()).map_err(core_store_error)?;
        let observed_at = DateTime::<Utc>::from(rejected.observed_at);
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(store_unavailable("record oauth access token rejected"))?;
        let Some(current) = self
            .lock_and_read_current(&mut transaction, &account_id)
            .await?
        else {
            return Ok(OAuthAccessTokenRejectedOutcome::AlreadyTerminalOrIneligible);
        };
        if current.revision() != rejected.expected_revision
            || UpstreamConnection::for_account(&current) != rejected.expected_connection
        {
            return Ok(OAuthAccessTokenRejectedOutcome::AlreadyTerminalOrIneligible);
        }
        if state_rank(current.credential_state(), current.last_error_reason()) >= 1
            || !current.has_refresh_token()
        {
            return Ok(OAuthAccessTokenRejectedOutcome::AlreadyTerminalOrIneligible);
        }
        let effective_expires_at = current
            .access_token_expires_at()
            .map(DateTime::<Utc>::from)
            .map(|expires| expires.min(observed_at))
            .unwrap_or(observed_at);
        let exhausted = effective_expires_at + TimeDelta::hours(2) <= observed_at;
        let new_state = if exhausted {
            CredentialState::Expired
        } else {
            CredentialState::Ready
        };
        let result = sqlx::query("update provider_accounts set access_token_expires_at = $3, credential_state = $4, last_error_reason = $5, last_error_message = coalesce($6, last_error_message), credential_observed_at = greatest(coalesce(credential_observed_at, $7), $7), updated_at = greatest(now(), updated_at, $7) where id = $1 and credential_revision = $2")
            .bind(&account_id)
            .bind(expected_revision)
            .bind(effective_expires_at)
            .bind(new_state.as_str())
            .bind(AccountErrorReason::AccessTokenExpired.as_str())
            .bind(rejected.message.as_deref())
            .bind(observed_at)
            .execute(&mut *transaction)
            .await
            .map_err(store_unavailable("record oauth access token rejected"))?;
        if result.rows_affected() != 1 {
            return Ok(OAuthAccessTokenRejectedOutcome::AlreadyTerminalOrIneligible);
        }
        transaction
            .commit()
            .await
            .map_err(store_unavailable("record oauth access token rejected"))?;
        self.notify_state_change();
        Ok(if exhausted {
            OAuthAccessTokenRejectedOutcome::WindowExhausted
        } else {
            OAuthAccessTokenRejectedOutcome::RetainedForRefresh
        })
    }

    async fn defer_account_refresh(
        &self,
        defer: DeferAccountRefresh,
    ) -> Result<bool, CoreStoreError> {
        let account_id = defer.account_id.as_str().to_owned();
        let expected_revision = to_i64(defer.expected_revision.get()).map_err(core_store_error)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(store_unavailable("defer account refresh"))?;
        let Some(current) = self
            .lock_and_read_current(&mut transaction, &account_id)
            .await?
        else {
            return Ok(false);
        };
        if current.revision() != defer.expected_revision
            || UpstreamConnection::for_account(&current) != defer.expected_connection
            || state_rank(current.credential_state(), current.last_error_reason()) != 0
        {
            return Ok(false);
        }
        let result = sqlx::query("update provider_accounts set next_refresh_at = $3, last_error_reason = coalesce($4, last_error_reason), last_error_message = coalesce($5, last_error_message), updated_at = greatest(now(), updated_at) where id = $1 and credential_revision = $2")
            .bind(&account_id)
            .bind(expected_revision)
            .bind(DateTime::<Utc>::from(defer.next_refresh_at))
            .bind(defer.error_reason.map(AccountErrorReason::as_str))
            .bind(defer.message.as_deref())
            .execute(&mut *transaction)
            .await
            .map_err(store_unavailable("defer account refresh"))?;
        if result.rows_affected() != 1 {
            return Ok(false);
        }
        transaction
            .commit()
            .await
            .map_err(store_unavailable("defer account refresh"))?;
        Ok(true)
    }

    async fn commit_automatic_oauth_refresh(
        &self,
        commit: AutomaticRefreshCommit,
    ) -> Result<AutomaticRefreshOutcome, CoreStoreError> {
        let account_id = commit.account_id.as_str().to_owned();
        let expected_revision = to_i64(commit.expected_revision.get()).map_err(core_store_error)?;
        let observed_at = DateTime::<Utc>::from(commit.observed_at);
        let ready_json = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(commit.ready_credential.clone().into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        let rt_only_json = match &commit.rt_only_credential {
            Some(credential) => Some(
                JsonObject::try_from_value(
                    "provider_credentials_json",
                    serde_json::Value::Object(credential.clone().into_inner()),
                    CREDENTIALS_MAX_BYTES,
                )
                .map_err(core_store_error)?,
            ),
            None => None,
        };
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(store_unavailable("commit automatic oauth refresh"))?;
        let Some(db_row) = self
            .lock_and_read_current(&mut transaction, &account_id)
            .await?
        else {
            return Ok(AutomaticRefreshOutcome::Stale);
        };
        if db_row.revision() != commit.expected_revision
            || UpstreamConnection::for_account(&db_row) != commit.expected_connection
        {
            return Ok(AutomaticRefreshOutcome::Stale);
        }
        let db_rank = state_rank(db_row.credential_state(), db_row.last_error_reason());
        if db_rank >= 1 {
            let Some(rt_only) = rt_only_json else {
                return Ok(AutomaticRefreshOutcome::Stale);
            };
            let saved = sqlx::query("update provider_accounts set provider_credentials_json = $3, credential_revision = credential_revision + 1, updated_at = greatest(now(), updated_at) where id = $1 and credential_revision = $2")
                .bind(&account_id)
                .bind(expected_revision)
                .bind(rt_only.as_value())
                .execute(&mut *transaction)
                .await
                .map_err(store_unavailable("commit automatic oauth refresh"))?;
            if saved.rows_affected() != 1 {
                return Ok(AutomaticRefreshOutcome::Stale);
            }
            transaction
                .commit()
                .await
                .map_err(store_unavailable("commit automatic oauth refresh"))?;
            return Ok(AutomaticRefreshOutcome::Stale);
        }
        let db_expires = db_row.access_token_expires_at().map(DateTime::<Utc>::from);
        let requires_new_at = db_row.last_error_reason()
            == Some(AccountErrorReason::AccessTokenExpired)
            || db_expires.is_some_and(|expires| expires <= observed_at);
        if !requires_new_at || commit.has_new_at {
            let new_expires = if commit.has_new_at {
                commit.new_at_expires_at.map(DateTime::<Utc>::from)
            } else {
                db_expires
            };
            let result = sqlx::query("update provider_accounts set provider_credentials_json = $3, credential_revision = credential_revision + 1, access_token_expires_at = $4, credential_state = $5, last_error_reason = null, last_error_message = null, next_refresh_at = null, credential_observed_at = greatest(coalesce(credential_observed_at, $6), $6), updated_at = greatest(now(), updated_at, $6) where id = $1 and credential_revision = $2")
                .bind(&account_id)
                .bind(expected_revision)
                .bind(ready_json.as_value())
                .bind(new_expires)
                .bind(commit.target_ready_state.as_str())
                .bind(observed_at)
                .execute(&mut *transaction)
                .await
                .map_err(store_unavailable("commit automatic oauth refresh"))?;
            if result.rows_affected() != 1 {
                return Ok(AutomaticRefreshOutcome::Stale);
            }
            if let Some(plan) = commit.native_refresh_plan.as_deref() {
                sqlx::query("insert into provider_account_native_refresh_plans (account_id, credential_revision, plan_type, observed_at) values ($1, $2, $3, clock_timestamp()) on conflict (account_id) do update set credential_revision = excluded.credential_revision, plan_type = excluded.plan_type, observed_at = excluded.observed_at")
                    .bind(&account_id)
                    .bind(expected_revision + 1)
                    .bind(plan)
                    .execute(&mut *transaction)
                    .await
                    .map_err(store_unavailable("commit automatic oauth refresh plan"))?;
            }
            transaction
                .commit()
                .await
                .map_err(store_unavailable("commit automatic oauth refresh"))?;
            self.notify_state_change();
            let new_revision = expected_revision
                .checked_add(1)
                .and_then(|value| u64::try_from(value).ok())
                .and_then(|value| CoreCredentialRevision::new(value).ok())
                .ok_or_else(|| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
            return Ok(AutomaticRefreshOutcome::Refreshed { new_revision });
        }
        let effective_expires_at = db_expires;
        let exhausted = effective_expires_at
            .is_some_and(|expires| expires + TimeDelta::hours(2) <= observed_at);
        let next_refresh_at = if exhausted {
            None
        } else {
            provider_refresh_backoff_at(
                &commit.account_id,
                commit.observed_at,
                commit.backoff_attempt.max(1),
                "automatic_refresh_deferred",
            )
            .ok()
            .map(DateTime::<Utc>::from)
        };
        let new_state = if exhausted {
            CredentialState::Expired
        } else {
            CredentialState::Ready
        };
        match rt_only_json {
            Some(rt_only) => {
                let result = sqlx::query("update provider_accounts set provider_credentials_json = $3, credential_revision = credential_revision + 1, access_token_expires_at = $4, credential_state = $5, last_error_reason = $6, next_refresh_at = $7, updated_at = greatest(now(), updated_at) where id = $1 and credential_revision = $2")
                    .bind(&account_id)
                    .bind(expected_revision)
                    .bind(rt_only.as_value())
                    .bind(effective_expires_at)
                    .bind(new_state.as_str())
                    .bind(AccountErrorReason::AccessTokenExpired.as_str())
                    .bind(next_refresh_at)
                    .execute(&mut *transaction)
                    .await
                    .map_err(store_unavailable("commit automatic oauth refresh"))?;
                if result.rows_affected() != 1 {
                    return Ok(AutomaticRefreshOutcome::Stale);
                }
            }
            None => {
                let result = sqlx::query("update provider_accounts set credential_state = $3, last_error_reason = $4, next_refresh_at = $5, updated_at = greatest(now(), updated_at) where id = $1 and credential_revision = $2")
                    .bind(&account_id)
                    .bind(expected_revision)
                    .bind(new_state.as_str())
                    .bind(AccountErrorReason::AccessTokenExpired.as_str())
                    .bind(next_refresh_at)
                    .execute(&mut *transaction)
                    .await
                    .map_err(store_unavailable("commit automatic oauth refresh"))?;
                if result.rows_affected() != 1 {
                    return Ok(AutomaticRefreshOutcome::Stale);
                }
            }
        }
        transaction
            .commit()
            .await
            .map_err(store_unavailable("commit automatic oauth refresh"))?;
        Ok(if exhausted {
            AutomaticRefreshOutcome::WindowExhausted
        } else {
            AutomaticRefreshOutcome::Deferred
        })
    }
}

impl PgProviderAccountRepository {
    async fn lock_and_read_current(
        &self,
        conn: &mut sqlx::PgConnection,
        account_id: &str,
    ) -> Result<Option<CoreProviderAccount>, CoreStoreError> {
        sqlx::query("select id from provider_accounts where id = $1 for update")
            .bind(account_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(store_unavailable("lock provider account"))?;
        let row = sqlx::query(rows::ACCOUNT_SELECT)
            .bind(account_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(store_unavailable("read provider account"))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let record = rows::account_record_from_row(row).map_err(core_store_error)?;
        core_account_from_summary(record.summary).map(Some)
    }
}

fn store_unavailable(_operation: &'static str) -> impl FnOnce(sqlx::Error) -> CoreStoreError {
    move |source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source)
}
