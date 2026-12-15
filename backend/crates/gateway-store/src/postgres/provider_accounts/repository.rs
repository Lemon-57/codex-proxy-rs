//! Pg 账号 repository：Core/Admin 端口实现与 admin 事务

use super::*;

#[async_trait]
pub trait ProviderAccountRepository: Send + Sync {
    async fn load_provider_account(&self, id: &str) -> StoreResult<Option<ProviderAccountRecord>>;
    async fn list_plugin_accounts(
        &self,
        provider_kind: Option<&str>,
        cursor: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<ProviderAccountSummary>>;
    async fn list_provider_accounts(
        &self,
        provider_kind: Option<&str>,
        include_disabled: bool,
    ) -> StoreResult<Vec<ProviderAccountSummary>>;
    async fn insert_provider_account(&self, account: NewProviderAccount) -> StoreResult<()>;
    async fn update_provider_account(&self, account: UpdateProviderAccount) -> StoreResult<bool>;
    async fn compare_and_swap_credentials(
        &self,
        update: ProviderCredentialUpdate,
    ) -> StoreResult<Revision>;
    async fn apply_provider_account_state(
        &self,
        update: ProviderAccountStateUpdate,
    ) -> StoreResult<bool>;
    async fn set_provider_account_enabled(&self, id: &str, enabled: bool) -> StoreResult<bool>;
    async fn touch_provider_quota_observation(
        &self,
        account_id: &str,
        expected_revision: Revision,
        observed_at: DateTime<Utc>,
    ) -> StoreResult<bool>;
    async fn apply_provider_quota_access(
        &self,
        account_id: &str,
        expected_revision: Revision,
        state: QuotaState,
    ) -> StoreResult<bool>;
    async fn delete_provider_account(&self, id: &str) -> StoreResult<bool>;
}

#[async_trait]
pub trait ProviderAccountAdminRepository: Send + Sync {
    async fn export_provider_accounts(
        &self,
        scope: ProviderAccountAdminScope,
        account_ids: Vec<String>,
    ) -> StoreResult<Vec<ProviderAccountRecord>>;

    async fn import_provider_accounts(
        &self,
        command: ImportProviderAccounts,
    ) -> StoreResult<ProviderAccountAdminImport>;

    async fn rotate_provider_account(
        &self,
        command: RotateProviderAccount,
    ) -> StoreResult<ProviderAccountAdminRotation>;

    async fn batch_update_provider_accounts_admin(
        &self,
        command: BatchUpdateProviderAccountsAdmin,
    ) -> StoreResult<Revision>;

    async fn recover_provider_account_admin(
        &self,
        command: RecoverProviderAccount,
    ) -> StoreResult<Revision>;

    async fn delete_provider_accounts_admin(
        &self,
        command: DeleteProviderAccounts,
    ) -> StoreResult<Revision>;
}

#[derive(Clone)]
pub struct PgProviderAccountRepository {
    pub(crate) pool: PgPool,
    state_notifications: Option<gateway_core::account::AccountStateNotifications>,
    protection: Option<std::sync::Arc<dyn gateway_core::provider_ports::ProviderCooldownPort>>,
}

impl PgProviderAccountRepository {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self {
            pool,
            protection: None,
            state_notifications: None,
        }
    }
    #[must_use]
    pub fn with_state_notifications(
        mut self,
        notifications: gateway_core::account::AccountStateNotifications,
    ) -> Self {
        self.state_notifications = Some(notifications);
        self
    }

    #[must_use]
    pub fn with_account_error_protection(
        mut self,
        protection: std::sync::Arc<dyn gateway_core::provider_ports::ProviderCooldownPort>,
    ) -> Self {
        self.protection = Some(protection);
        self
    }

    pub(super) async fn load_export_records(
        &self,
        provider_kind: &str,
        ids: &[String],
        authentication_kinds: Option<&[&str]>,
    ) -> StoreResult<Vec<ProviderAccountRecord>> {
        let rows = sqlx::query(ACCOUNT_SELECT_BY_IDS)
            .bind(ids)
            .bind(provider_kind)
            .bind(authentication_kinds)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("export provider accounts", source))?;
        rows.into_iter().map(account_record_from_row).collect()
    }

    pub(super) async fn list_provider_account_summaries(
        &self,
        provider_kind: Option<&str>,
        include_disabled: bool,
        account_ids: Option<&[&str]>,
        omissions: Option<&gateway_core::account::AccountCatalogOmissions>,
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        let mut query = sqlx::QueryBuilder::<Postgres>::new(concat!(
            "select coalesce(proxy_enabled, true) as outbound_proxy_enabled, coalesce(max_websocket_connections, 0) as outbound_proxy_max_websocket_connections, auto_location, detected_location_json, location_country, location_region, location_city, location_timezone, outbound_proxy_id, outbound_proxy_url, id, provider_kind, name, notes, supplier, manual_starts_at, manual_expires_at, scheduling_ends_at, email, upstream_user_id,
                    upstream_account_id, plan_type, authentication_kind, credential_revision, has_refresh_token,
                    access_token_expires_at, next_refresh_at, enabled, quota_settings, quota_paused, auto_use_quota_credits, concurrency_limit, weight, model_access_json, credential_state,
                    credential_observed_at, quota_access_state, quota_evidence,
                    quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_limit_window_minutes,
                    quota_observed_at, last_error_reason, last_error_message, created_at, updated_at,",
            egress_columns!("provider_accounts.id"), "
             from provider_accounts
             left join (select id as location_proxy_id, enabled as proxy_enabled, max_websocket_connections, auto_location, detected_location_json, location_country, location_region, location_city, location_timezone from outbound_proxies) proxy_location
               on outbound_proxy_id = location_proxy_id
             where true",
        ));
        if let Some(provider_kind) = provider_kind {
            query.push(" and provider_kind = ").push_bind(provider_kind);
        }
        if !include_disabled {
            query.push(" and enabled");
        }
        if let Some(account_ids) = account_ids {
            query
                .push(" and id = any(")
                .push_bind(account_ids)
                .push("::text[])");
        }
        if let Some(omit) = omissions {
            let hashes = omit
                .documents
                .iter()
                .map(<[u8; 32]>::as_slice)
                .collect::<Vec<_>>();
            let exceptions = omit
                .exceptions
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>();
            query.push(" and not exists (select 1 from provider_account_model_catalogs c
                where c.account_id=provider_accounts.id and c.credential_revision=provider_accounts.credential_revision
                and c.plan_type is not distinct from provider_accounts.plan_type and c.document_hash=any(")
                .push_bind(hashes).push("::bytea[]) and c.observed_at <= ").push_bind(DateTime::<Utc>::from(omit.as_of))
                .push(" and not (c.account_id=any(").push_bind(exceptions).push("::text[])))");
        }
        query.push(" order by provider_kind, name, id");
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("list provider accounts", source))?;
        rows.into_iter()
            .map(ProviderAccountSummary::try_from)
            .collect()
    }

    /// PostgreSQL 已提交的凭据结果不能因可丢失运行态失败而回报未提交
    pub(super) async fn advance_protection_revision(&self, account: &str, revision: Revision) {
        let Some(protection) = &self.protection else {
            return;
        };
        let (Ok(account), Ok(revision)) = (
            CoreProviderAccountId::new(account),
            CoreCredentialRevision::new(revision.get()),
        ) else {
            return;
        };
        if !matches!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                protection.advance_protection_revision(&account, revision)
            )
            .await,
            Ok(Ok(_))
        ) {
            tracing::warn!("credential committed but account protection revision was not advanced");
        }
    }
}

#[async_trait]
impl ProviderAccountRepository for PgProviderAccountRepository {
    async fn load_provider_account(&self, id: &str) -> StoreResult<Option<ProviderAccountRecord>> {
        require_nonempty(ENTITY, "id", id)?;
        let row = sqlx::query(ACCOUNT_SELECT)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("load provider account", source))?;
        row.map(account_record_from_row).transpose()
    }

    async fn list_plugin_accounts(
        &self,
        provider_kind: Option<&str>,
        cursor: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        if provider_kind.is_some_and(str::is_empty) {
            return Err(invalid("account provider kind must not be empty"));
        }
        if limit <= 0 {
            return Err(invalid("plugin account page limit must be positive"));
        }
        let rows = sqlx::query(concat!(
            "select coalesce(proxy_enabled, true) as outbound_proxy_enabled, coalesce(max_websocket_connections, 0) as outbound_proxy_max_websocket_connections, auto_location, detected_location_json, location_country, location_region, location_city, location_timezone, outbound_proxy_id, outbound_proxy_url, id, provider_kind, name, notes, supplier, manual_starts_at, manual_expires_at, scheduling_ends_at, email, upstream_user_id,
                    upstream_account_id, plan_type, authentication_kind, credential_revision, has_refresh_token,
                    access_token_expires_at, next_refresh_at, enabled, quota_settings, quota_paused, auto_use_quota_credits, concurrency_limit, weight, model_access_json, credential_state,
                    credential_observed_at, quota_access_state, quota_evidence,
                    quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_limit_window_minutes,
                    quota_observed_at, last_error_reason, last_error_message, created_at, updated_at,",
            egress_columns!("provider_accounts.id"), "
               from provider_accounts
               left join (select id as location_proxy_id, enabled as proxy_enabled, max_websocket_connections, auto_location, detected_location_json, location_country, location_region, location_city, location_timezone from outbound_proxies) proxy_location
                 on outbound_proxy_id = location_proxy_id
              where ($1::text is null or provider_kind = $1)
                and ($2::text is null or id > $2)
              order by id
              limit $3",
        ))
        .bind(provider_kind)
        .bind(cursor)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("list plugin accounts", source))?;
        rows.into_iter()
            .map(ProviderAccountSummary::try_from)
            .collect()
    }

    async fn list_provider_accounts(
        &self,
        provider_kind: Option<&str>,
        include_disabled: bool,
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        self.list_provider_account_summaries(provider_kind, include_disabled, None, None)
            .await
    }

    async fn insert_provider_account(&self, account: NewProviderAccount) -> StoreResult<()> {
        account.validate()?;
        let credential_state = account.credential_state;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| postgres_unavailable("begin provider account insert", source))?;
        let proxy_id = match account.outbound_proxy.as_ref() {
            Some(proxy) => Some(
                super::super::proxies::ensure_proxy_for_url(&mut transaction, proxy, None)
                    .await?
                    .0,
            ),
            None => None,
        };
        sqlx::query(
            "insert into provider_accounts (
               outbound_proxy_url, outbound_proxy_id, id, provider_kind, name, email, upstream_user_id,
               upstream_account_id, plan_type, authentication_kind, provider_credentials_json, credential_revision,
               has_refresh_token, access_token_expires_at, next_refresh_at, enabled,
               concurrency_limit, weight, model_access_json, credential_state, provider_quota_json,
               credential_observed_at, quota_access_observed_at, quota_observed_at, created_at, updated_at
             ) values (
               $18, $19, $1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10, $11, $12, $13,
               $14, $15, coalesce($20, '{\"mode\":\"all\",\"models\":[]}'::jsonb), $16, null, $17, null, null, now(), greatest(now(), $17)
             )",
        )
        .bind(account.id)
        .bind(account.provider_kind)
        .bind(account.name)
        .bind(account.email)
        .bind(account.upstream_user_id)
        .bind(account.upstream_account_id)
        .bind(account.plan_type)
        .bind(account.authentication_kind)
        .bind(account.provider_credentials_json.as_value())
        .bind(account.has_refresh_token)
        .bind(account.access_token_expires_at)
        .bind(account.next_refresh_at)
        .bind(account.enabled)
        .bind(account.concurrency_limit.map(|limit| i64::from(limit.get())))
        .bind(i16::try_from(account.weight.get()).map_err(|source| invalid("invalid weight").with_source(source))?)
        .bind(credential_state.as_str())
        .bind(account.credential_observed_at)
        .bind(account.outbound_proxy.as_ref().map(|proxy| proxy.expose_url()))
        .bind(proxy_id)
        .bind(account.model_access.as_ref().map(sqlx::types::Json))
        .execute(&mut *transaction)
        .await
        .map_err(|source| postgres_unavailable("insert provider account", source))?;
        transaction
            .commit()
            .await
            .map_err(|source| postgres_unavailable("commit provider account insert", source))?;
        Ok(())
    }

    async fn update_provider_account(&self, account: UpdateProviderAccount) -> StoreResult<bool> {
        require_nonempty(ENTITY, "id", &account.id)?;
        let result = sqlx::query(
            "update provider_accounts
             set name = $2, email = $3, plan_type = $4, updated_at = greatest(now(), updated_at)
             where id = $1",
        )
        .bind(account.id)
        .bind(account.name)
        .bind(account.email)
        .bind(account.plan_type)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("update provider account", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn compare_and_swap_credentials(
        &self,
        update: ProviderCredentialUpdate,
    ) -> StoreResult<Revision> {
        require_nonempty(ENTITY, "account_id", &update.account_id)?;
        validate_object_size(
            "provider_credentials_json",
            &update.provider_credentials_json,
            CREDENTIALS_MAX_BYTES,
        )?;
        if !update.has_refresh_token && update.next_refresh_at.is_some() {
            return Err(invalid("next_refresh_at requires a refresh token"));
        }
        let next = sqlx::query_scalar::<_, i64>(
            "update provider_accounts
             set quota_warmup_state = case when $7 then quota_warmup_state else '{}'::jsonb end, quota_warmup_revision = provider_accounts.quota_warmup_revision + 1, provider_quota_json = case when $7 then provider_quota_json else null end, quota_paused = case when $7 then quota_paused else false end,
                 quota_observed_at = case when $7 then quota_observed_at else null end,
                 provider_credentials_json = $3,
                 credential_revision = credential_revision + 1,
                 has_refresh_token = $4,
                 access_token_expires_at = case when $8 then access_token_expires_at else $5 end,
                 next_refresh_at = $6,
                 updated_at = greatest(now(), updated_at)
             where id = $1 and credential_revision = $2
             returning credential_revision",
        )
        .bind(&update.account_id)
        .bind(to_i64(update.expected_revision.get())?)
        .bind(update.provider_credentials_json.as_value())
        .bind(update.has_refresh_token)
        .bind(update.access_token_expires_at)
        .bind(update.next_refresh_at)
        .bind(update.preserve_profile)
        .bind(update.preserve_access_token_expiry)
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("compare and swap provider credentials", source))?
        .ok_or(StoreError::Conflict {
            source: None,
            entity: ENTITY,
            id: update.account_id.clone(),
            kind: ConflictKind::StaleRevision,
        })?;
        let revision = Revision::new(to_u64(next)?)?;
        self.advance_protection_revision(&update.account_id, revision)
            .await;
        Ok(revision)
    }

    async fn apply_provider_account_state(
        &self,
        update: ProviderAccountStateUpdate,
    ) -> StoreResult<bool> {
        self.apply_provider_account_state_on(&self.pool, update)
            .await
            .map(|(updated, changed)| {
                if changed && let Some(notifications) = &self.state_notifications {
                    notifications.notify();
                }
                updated
            })
    }

    async fn set_provider_account_enabled(&self, id: &str, enabled: bool) -> StoreResult<bool> {
        require_nonempty(ENTITY, "id", id)?;
        let result = sqlx::query(
            "update provider_accounts set enabled = $2, updated_at = greatest(now(), updated_at) where id = $1",
        )
        .bind(id)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("set provider account enabled state", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn apply_provider_quota_access(
        &self,
        account_id: &str,
        expected_revision: Revision,
        state: QuotaState,
    ) -> StoreResult<bool> {
        write_quota_access(&self.pool, account_id, expected_revision, state).await
    }

    async fn touch_provider_quota_observation(
        &self,
        account_id: &str,
        expected_revision: Revision,
        observed_at: DateTime<Utc>,
    ) -> StoreResult<bool> {
        require_nonempty(ENTITY, "account_id", account_id)?;
        let result = sqlx::query(
            "update provider_accounts
             set quota_observed_at = $3, updated_at = greatest(now(), updated_at, $3)
             where id = $1 and credential_revision = $2
               and provider_quota_json is not null
               and (quota_observed_at is null or quota_observed_at <= $3)",
        )
        .bind(account_id)
        .bind(to_i64(expected_revision.get())?)
        .bind(observed_at)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("touch provider quota observation", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn delete_provider_account(&self, id: &str) -> StoreResult<bool> {
        require_nonempty(ENTITY, "id", id)?;
        let deleted = sqlx::query_scalar::<_, bool>(
            "with deleted as (delete from provider_accounts where id = $1 and not enabled returning id),
             observations as (delete from provider_account_native_refresh_plans where account_id in (select id from deleted))
             select exists(select 1 from deleted)",
        )
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("delete disabled provider account", source))?;
        Ok(deleted)
    }
}

#[async_trait]
impl ProviderAccountAdminRepository for PgProviderAccountRepository {
    async fn export_provider_accounts(
        &self,
        scope: ProviderAccountAdminScope,
        account_ids: Vec<String>,
    ) -> StoreResult<Vec<ProviderAccountRecord>> {
        scope.validate()?;
        validate_admin_account_ids(&account_ids)?;
        let records = self
            .load_export_records(&scope.provider_kind, &account_ids, None)
            .await?;
        if records.len() != account_ids.len() {
            return Err(invalid(
                "one or more exported accounts are missing or outside the Provider scope",
            ));
        }
        Ok(records)
    }

    async fn import_provider_accounts(
        &self,
        command: ImportProviderAccounts,
    ) -> StoreResult<ProviderAccountAdminImport> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin import", source)
        })?;
        let result = import_provider_accounts_in_transaction(&mut transaction, command).await;
        let imported =
            finish_admin_transaction(transaction, result, "provider account admin import").await?;
        use futures::{StreamExt as _, stream};
        stream::iter(&imported.credential_revisions)
            .for_each_concurrent(32, |(account, revision)| {
                self.advance_protection_revision(account, *revision)
            })
            .await;
        Ok(imported)
    }

    async fn rotate_provider_account(
        &self,
        command: RotateProviderAccount,
    ) -> StoreResult<ProviderAccountAdminRotation> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin rotation", source)
        })?;
        let account_id = command.credential.account_id.clone();
        let result =
            rotate_provider_account_admin_in_transaction(&mut transaction, command, false).await;
        let rotation =
            finish_admin_transaction(transaction, result, "provider account admin rotation")
                .await?;
        self.advance_protection_revision(&account_id, rotation.credential_revision)
            .await;
        Ok(rotation)
    }

    async fn batch_update_provider_accounts_admin(
        &self,
        command: BatchUpdateProviderAccountsAdmin,
    ) -> StoreResult<Revision> {
        validate_batch_update_account_ids(&command.account_ids)?;
        if let Some(group_ids) = &command.group_ids {
            validate_batch_update_group_ids(group_ids)?;
        }
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin state change", source)
        })?;
        let result = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            let mut changed = BTreeSet::new();
            if command.quota_settings.is_some() {
                for id in &command.account_ids {
                    let pause = command.pauses.get(id).ok_or_else(|| invalid("缺少额度桶设置结论"))?;
                    if pause.previous_settings != pause.settings {
                        changed.insert("quota_settings".to_owned());
                    }
                    let updated = sqlx::query("update provider_accounts set quota_settings = $2, quota_paused = $3
                        where id = $1 and credential_revision = $4 and quota_settings = $6
                          and ($7 or quota_observed_at is not distinct from $5)")
                        .bind(id).bind(sqlx::types::Json(&pause.settings)).bind(pause.paused)
                        .bind(to_i64(pause.revision.get())?).bind(pause.observed_at)
                        .bind(sqlx::types::Json(&pause.previous_settings)).bind(pause.settings.is_empty())
                        .execute(&mut *transaction).await.map_err(|source| postgres_unavailable("set account quota settings", source))?;
                    if updated.rows_affected() == 0 {
                        return Err(StoreError::Conflict { source: None, entity: ENTITY, id: id.clone(), kind: ConflictKind::StaleRevision });
                    }
                }
            }
            changed.extend(update_provider_accounts_scheduling_in_transaction(
                &mut transaction,
                &command.account_ids,
                command.enabled,
                command.concurrency_limit,
                command.weight,
                command.model_access.as_ref(),
                command.outbound_proxy.as_ref(),
            )
            .await?);
            changed.extend(update_provider_account_scheduling_ends_in_transaction(
                &mut transaction,
                &command.account_ids,
                command.scheduling_ends_at,
                command.expected_scheduling_ends_at,
            )
            .await?);
            if let Some(enabled) = command.auto_use_quota_credits {
                let update = sqlx::query("update provider_accounts set auto_use_quota_credits = $2 where id = any($1) and auto_use_quota_credits <> $2")
                    .bind(&command.account_ids).bind(enabled).execute(&mut *transaction).await
                    .map_err(|source| postgres_unavailable("set account quota credits policy", source))?;
                if update.rows_affected() > 0 {
                    changed.insert("auto_use_quota_credits".to_owned());
                }
            }
            if let Some(group_ids) = &command.group_ids
                && replace_account_group_assignments_in_transaction(&mut transaction, &command.account_ids, group_ids).await?
            {
                changed.insert("groups".to_owned());
            }
            if set_platform_icon(&mut transaction, &command.account_ids, command.platform_icon.as_deref()).await? {
                changed.insert("platform_icon".to_owned());
            }
            if let Some(notes) = command.notes.as_deref()
                && update_provider_account_notes_in_transaction(&mut transaction, &command.account_ids, notes).await?
            {
                changed.insert("notes".to_owned());
            }
            changed.extend(update_provider_account_manual_details_in_transaction(
                &mut transaction,
                &command.account_ids,
                command.supplier.as_deref(),
                command.manual_starts_at,
                command.manual_expires_at,
            )
            .await?);
            if let Some(name) = command.name.as_deref()
                && update_provider_account_name_in_transaction(&mut transaction, &command.account_ids, name).await?
            {
                changed.insert("name".to_owned());
            }
            let mut audit = command.audit;
            audit.changed_fields = changed.into_iter().collect();
            append_admin_audit_event_in_transaction(&mut transaction, audit, revision).await?;
            Ok(revision)
        }
        .await;
        finish_admin_transaction(transaction, result, "provider account admin state change").await
    }

    async fn recover_provider_account_admin(
        &self,
        command: RecoverProviderAccount,
    ) -> StoreResult<Revision> {
        validate_admin_account_ids(std::slice::from_ref(&command.account_id))?;
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin recovery", source)
        })?;
        let result = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            let recovered = sqlx::query_scalar::<_, String>(
                "update provider_accounts
                 set enabled = true,
                     credential_state = case when credential_state = 'unknown' then 'unknown' else 'ready' end,
                     credential_observed_at = now(),
                     access_token_expires_at = case
                         when access_token_expires_at <= now() then null
                         else access_token_expires_at
                     end,
                     provider_quota_json = null, quota_paused = false, quota_warmup_state = '{}'::jsonb, quota_warmup_revision = provider_accounts.quota_warmup_revision + 1,
                     quota_observed_at = null,
                     quota_access_state = 'allowed',
                     quota_evidence = null,
                     quota_access_observed_at = now(),
                     quota_reset_at = null,
                     quota_exhaustion_deadline = null,
                     quota_limit_window_minutes = null,
                     last_error_reason = null,
                     last_error_message = null,
                     updated_at = greatest(now(), updated_at)
                 where id = $1
                 returning id",
            )
            .bind(&command.account_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|source| postgres_unavailable("recover provider account state", source))?
            .ok_or_else(|| StoreError::NotFound {
                source: None,
                entity: ENTITY,
                id: command.account_id.clone(),
            })?;
            append_admin_audit_event_in_transaction(&mut transaction, command.audit, revision)
                .await?;
            Ok((revision, recovered))
        }
        .await;
        finish_admin_transaction(transaction, result, "provider account admin recovery")
            .await
            .map(|(revision, _)| revision)
    }

    async fn delete_provider_accounts_admin(
        &self,
        command: DeleteProviderAccounts,
    ) -> StoreResult<Revision> {
        command.scope.validate()?;
        validate_admin_account_ids(&command.account_ids)?;
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin deletion", source)
        })?;
        let result = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            delete_provider_accounts_in_transaction(
                &mut transaction,
                &command.scope,
                &command.account_ids,
            )
            .await?;
            append_admin_audit_event_in_transaction(&mut transaction, command.audit, revision)
                .await?;
            Ok(revision)
        }
        .await;
        finish_admin_transaction(transaction, result, "provider account admin deletion").await
    }
}

async fn update_provider_account_name_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    name: &str,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "update provider_accounts set name = $2
         where id = any($1::text[]) and name is distinct from $2",
    )
    .bind(account_ids)
    .bind(name.trim())
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("update provider account name", source))?;
    Ok(result.rows_affected() > 0)
}

async fn set_platform_icon(
    transaction: &mut Transaction<'_, Postgres>,
    ids: &[String],
    icon: Option<&str>,
) -> StoreResult<bool> {
    let Some(icon) = icon else { return Ok(false) };
    let result = sqlx::query(
        "update provider_accounts set platform_icon = nullif($2, '')
         where id = any($1) and platform_icon is distinct from nullif($2, '')",
    )
    .bind(ids)
    .bind(icon)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("set account platform icon", source))?;
    Ok(result.rows_affected() > 0)
}

async fn update_provider_account_notes_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    notes: &str,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "update provider_accounts set notes = nullif($2, '')
         where id = any($1::text[]) and notes is distinct from nullif($2, '')",
    )
    .bind(account_ids)
    .bind(notes.trim())
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("update provider account notes", source))?;
    Ok(result.rows_affected() > 0)
}

async fn replace_account_group_assignments_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    group_ids: &[AccountGroupId],
) -> StoreResult<bool> {
    let group_ids = group_ids
        .iter()
        .map(|group_id| group_id.as_str().to_owned())
        .collect::<Vec<_>>();
    if !group_ids.is_empty() {
        let known_group_count = sqlx::query_scalar::<_, i64>(
            "select count(*)::bigint from account_groups where id = any($1::text[])",
        )
        .bind(&group_ids)
        .fetch_one(&mut **transaction)
        .await
        .map_err(|source| postgres_unavailable("validate account group assignment", source))?;
        if usize::try_from(known_group_count).ok() != Some(group_ids.len()) {
            return Err(StoreError::NotFound {
                source: None,
                entity: "account group",
                id: "one or more group IDs".to_owned(),
            });
        }
    }
    let removed = sqlx::query(
        "delete from account_group_accounts where provider_account_id = any($1::text[])
         and not (account_group_id = any($2::text[]))",
    )
    .bind(account_ids)
    .bind(&group_ids)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("clear account group assignments", source))?;
    if group_ids.is_empty() {
        return Ok(removed.rows_affected() > 0);
    }
    let added = sqlx::query(
        "insert into account_group_accounts
         (account_group_id, provider_account_id, created_at)
         select group_id, account_id, now()
         from unnest($1::text[]) group_id
         cross join unnest($2::text[]) account_id
         on conflict (account_group_id, provider_account_id) do nothing",
    )
    .bind(group_ids)
    .bind(account_ids)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("assign accounts to groups", source))?;
    Ok(removed.rows_affected() > 0 || added.rows_affected() > 0)
}

pub(crate) async fn upsert_provider_account_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account: &NewProviderAccount,
) -> StoreResult<(String, Revision)> {
    account.validate()?;
    let credential_state = account.credential_state;
    let proxy_id = match account.outbound_proxy.as_ref() {
        Some(proxy) => Some(
            super::super::proxies::ensure_proxy_for_url(transaction, proxy, None)
                .await?
                .0,
        ),
        None => None,
    };
    let imported = sqlx::query_as::<_, (String, i64)>(
        "insert into provider_accounts (
           outbound_proxy_url, outbound_proxy_id, id, provider_kind, name, email, upstream_user_id,
           upstream_account_id, plan_type, authentication_kind, provider_credentials_json, credential_revision,
           has_refresh_token, access_token_expires_at, next_refresh_at, enabled,
           concurrency_limit, weight, model_access_json, credential_state, provider_quota_json,
           credential_observed_at, quota_access_observed_at, quota_observed_at, created_at, updated_at
         ) values (
           $18, $19, $1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10, $11, $12, $13,
           $14, $15, coalesce($20, '{\"mode\":\"all\",\"models\":[]}'::jsonb), $16, null, $17, null, null, now(), greatest(now(), $17)
         )
         on conflict (
           provider_kind,
           upstream_user_id,
           (coalesce(upstream_account_id, ''))
         ) do update set
           model_access_json = coalesce($20, provider_accounts.model_access_json),
           name = excluded.name,
           email = excluded.email,
           plan_type = case when $21 and provider_accounts.authentication_kind = excluded.authentication_kind
                           then coalesce(excluded.plan_type, provider_accounts.plan_type) else excluded.plan_type end,
           authentication_kind = excluded.authentication_kind,
           provider_credentials_json = excluded.provider_credentials_json,
           outbound_proxy_url = coalesce(excluded.outbound_proxy_url, provider_accounts.outbound_proxy_url),
           outbound_proxy_id = coalesce(excluded.outbound_proxy_id, provider_accounts.outbound_proxy_id),
           credential_revision = provider_accounts.credential_revision + 1,
           has_refresh_token = excluded.has_refresh_token,
           access_token_expires_at = excluded.access_token_expires_at,
           next_refresh_at = excluded.next_refresh_at,
           enabled = excluded.enabled,
           credential_state = excluded.credential_state,
           (provider_quota_json, quota_observed_at) = (
               select provider_accounts.provider_quota_json, provider_accounts.quota_observed_at
               where provider_accounts.quota_paused or excluded.outbound_proxy_url is null
                  or provider_accounts.outbound_proxy_url is not distinct from excluded.outbound_proxy_url
           ),
           quota_warmup_revision = provider_accounts.quota_warmup_revision + 1,
           credential_observed_at = excluded.credential_observed_at,
           last_error_reason = null,
           last_error_message = null,
           updated_at = greatest(now(), provider_accounts.updated_at, excluded.credential_observed_at)
         where provider_accounts.authentication_kind = excluded.authentication_kind
            or not exists (select 1 from provider_account_egress_members m
                           where m.account_id = provider_accounts.id)
         returning id, credential_revision",
    )
    .bind(&account.id)
    .bind(&account.provider_kind)
    .bind(&account.name)
    .bind(&account.email)
    .bind(&account.upstream_user_id)
    .bind(&account.upstream_account_id)
    .bind(&account.plan_type)
    .bind(&account.authentication_kind)
    .bind(account.provider_credentials_json.as_value())
    .bind(account.has_refresh_token)
    .bind(account.access_token_expires_at)
    .bind(account.next_refresh_at)
    .bind(account.enabled)
    .bind(account.concurrency_limit.map(|limit| i64::from(limit.get())))
    .bind(i16::try_from(account.weight.get()).map_err(|source| invalid("invalid weight").with_source(source))?)
    .bind(credential_state.as_str())
    .bind(account.credential_observed_at)
    .bind(account.outbound_proxy.as_ref().map(|proxy| proxy.expose_url()))
    .bind(proxy_id)
    .bind(account.model_access.as_ref().map(sqlx::types::Json))
    .bind(account.preserve_catalog_etag.is_some())
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            StoreError::Conflict {
                source: Some(error.into()),
                entity: ENTITY,
                id: account.id.clone(),
                kind: ConflictKind::InvalidTransition,
            }
        } else {
            postgres_unavailable("upsert provider account in admin transaction", error)
        }
    })?
    .ok_or_else(|| StoreError::Conflict {
        source: None,
        entity: ENTITY,
        id: account.id.clone(),
        kind: ConflictKind::InvalidTransition,
    })?;
    let (id, revision) = imported;
    if revision > 1 {
        let carried = match &account.preserve_catalog_etag {
            Some(etag) => PgProviderAccountRepository::carry_model_catalog(
                transaction,
                &id,
                revision - 1,
                revision,
                etag,
            )
            .await
            .map_err(|error| postgres_unavailable("carry imported account catalog", error))?,
            None => false,
        };
        // 目录无法续接时，一并清除依赖旧模型和套餐的额度观测
        if !carried {
            sqlx::query("update provider_accounts set
                plan_type = $2,
                provider_quota_json = null, quota_paused = false, quota_warmup_state = '{}'::jsonb,
                quota_access_state = 'unknown', quota_evidence = null, quota_access_observed_at = null,
                quota_reset_at = null, quota_exhaustion_deadline = null, quota_limit_window_minutes = null,
                quota_observed_at = null where id = $1")
                .bind(&id)
                .bind(&account.plan_type)
                .execute(&mut **transaction)
                .await
                .map_err(|error| postgres_unavailable("reset imported account quota", error))?;
        }
    }
    Ok((id, Revision::new(to_u64(revision)?)?))
}

pub(crate) async fn rotate_provider_account_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    scope: &ProviderAccountAdminScope,
    profile: &UpdateProviderAccount,
    replacement_identity: Option<&ProviderAccountIdentity>,
    update: &ProviderCredentialUpdate,
    preserve_name: bool,
) -> StoreResult<Revision> {
    let replace_identity = replacement_identity.is_some();
    let upstream_user_id = replacement_identity.map(ProviderAccountIdentity::upstream_user_id);
    let upstream_account_id =
        replacement_identity.and_then(ProviderAccountIdentity::upstream_account_id);
    // 保留同身份的耗尽事实，额度快照仅在资料与身份均未变化时沿用
    // 事务时间可能早于应用写入的额度观测，保留既有时间下界，避免轮换破坏时间约束
    let previous = to_i64(update.expected_revision.get())?;
    let next = sqlx::query_scalar::<_, i64>(
        "with rotated as (
         update provider_accounts
         set name = case when $14 or $16 then name else $4 end,
             email = case when $14 then email else $5 end,
             plan_type = case when $14 then plan_type else $6 end,
             quota_warmup_state = case when not $11 and $14 then quota_warmup_state else '{}'::jsonb end,
             quota_warmup_revision = provider_accounts.quota_warmup_revision + 1,
             provider_quota_json = case when not $11 and $14 then provider_quota_json else null end,
             quota_paused = case when not $11 and $14 then quota_paused else false end,
             quota_observed_at = case when not $11 and $14 then quota_observed_at else null end,
             quota_access_state = case when $11 then 'unknown' else quota_access_state end,
             quota_evidence = case when $11 then null else quota_evidence end,
             quota_access_observed_at = case when $11 then null else quota_access_observed_at end,
             quota_reset_at = case when $11 then null else quota_reset_at end,
             quota_exhaustion_deadline = case when $11 then null else quota_exhaustion_deadline end,
             quota_limit_window_minutes = case when $11 then null else quota_limit_window_minutes end,
             provider_credentials_json = $7,
             credential_revision = credential_revision + 1,
             has_refresh_token = $8,
             access_token_expires_at = case when $17 then access_token_expires_at else $9 end,
             next_refresh_at = $10,
             upstream_user_id = case when $11::boolean then $12::text else upstream_user_id end,
             upstream_account_id = case when $11::boolean then $13::text else upstream_account_id end,
             credential_state = case
                 when $15::boolean then credential_state
                 when $11::boolean or credential_state <> 'unknown' then 'ready'
                 else 'unknown'
             end,
             credential_observed_at = case
                 when $15::boolean then credential_observed_at
                 else now()
             end,
             last_error_reason = case when not $15::boolean then null else last_error_reason end,
             last_error_message = case when not $15::boolean then null else last_error_message end,
             updated_at = greatest(now(), updated_at)
         where id = $1 and provider_kind = $2
           and credential_revision = $3
         returning id, credential_revision
         ), observed as (
            insert into provider_account_native_refresh_plans (account_id, credential_revision, plan_type, observed_at)
            select id, credential_revision, $18::text, clock_timestamp() from rotated where $18 is not null
            on conflict (account_id) do update set credential_revision = excluded.credential_revision,
                plan_type = excluded.plan_type, observed_at = excluded.observed_at
         ) select credential_revision from rotated",
    )
    .bind(&update.account_id)
    .bind(&scope.provider_kind)
    .bind(previous)
    .bind(&profile.name)
    .bind(&profile.email)
    .bind(&profile.plan_type)
    .bind(update.provider_credentials_json.as_value())
    .bind(update.has_refresh_token)
    .bind(update.access_token_expires_at)
    .bind(update.next_refresh_at)
    .bind(replace_identity)
    .bind(upstream_user_id)
    .bind(upstream_account_id)
    .bind(update.preserve_profile)
    .bind(update.preserve_credential_state)
    .bind(preserve_name)
    .bind(update.preserve_access_token_expiry)
    .bind(&update.native_refresh_plan)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            StoreError::Conflict {
                source: Some(error.into()),
                entity: ENTITY,
                id: update.account_id.clone(),
                kind: ConflictKind::InvalidTransition,
            }
        } else {
            postgres_unavailable("rotate provider account in admin transaction", error)
        }
    })?
    .ok_or_else(|| StoreError::Conflict {
        source: None,
        entity: ENTITY,
        id: update.account_id.clone(),
        kind: ConflictKind::StaleRevision,
    })?;
    if let Some(etag) = update.preserve_catalog_etag.as_deref()
        && !replace_identity
    {
        PgProviderAccountRepository::carry_model_catalog(
            transaction,
            &update.account_id,
            previous,
            next,
            etag,
        )
        .await
        .map_err(|error| postgres_unavailable("carry account model catalog", error))?;
    }
    Revision::new(to_u64(next)?)
}

pub(crate) async fn update_provider_accounts_scheduling_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    enabled: Option<bool>,
    concurrency_limit: Option<Option<AccountConcurrencyLimit>>,
    weight: Option<AccountWeight>,
    model_access: Option<&gateway_core::account::AccountModelAccess>,
    outbound_proxy: Option<&gateway_admin::model::proxies::AccountProxySelection>,
) -> StoreResult<Vec<String>> {
    let (proxy_id, proxy) = match outbound_proxy {
        Some(selection) => {
            super::super::proxies::resolve_proxy_selection(transaction, selection).await?
        }
        None => (None, None),
    };
    // 只把发生变化的列名交给审计，代理地址在数据库内比较
    let (updated, changed) = sqlx::query_as::<_, (i64, Vec<String>)>(
        "with saved as (update provider_accounts
         set enabled = coalesce($2, enabled), concurrency_limit = case when $9 then $3 else concurrency_limit end, weight = coalesce($4, weight), updated_at = greatest(now(), updated_at),
             (provider_quota_json, quota_observed_at) = (
                 select provider_quota_json, quota_observed_at
                 where quota_paused or not $5 or outbound_proxy_url is not distinct from $6
             ),
             outbound_proxy_url = case when $5 then $6 else outbound_proxy_url end,
             outbound_proxy_id = case when $5 then $7 else outbound_proxy_id end,
             model_access_json = coalesce($8, model_access_json)
         where id = any($1::text[])
         returning id, enabled, concurrency_limit, weight, model_access_json, outbound_proxy_id, outbound_proxy_url)
         select count(*), array_remove(array[
             case when bool_or(a.enabled is distinct from s.enabled) then 'enabled' end,
             case when bool_or(a.concurrency_limit is distinct from s.concurrency_limit) then 'concurrency_limit' end,
             case when bool_or(a.weight is distinct from s.weight) then 'weight' end,
             case when bool_or(a.model_access_json is distinct from s.model_access_json) then 'model_access' end,
             case when bool_or(a.outbound_proxy_id is distinct from s.outbound_proxy_id
                     or a.outbound_proxy_url is distinct from s.outbound_proxy_url) then 'outbound_proxy' end
         ], null)
         from saved s join provider_accounts a using (id)",
    )
    .bind(account_ids)
    .bind(enabled)
    .bind(concurrency_limit.flatten().map(|limit| i64::from(limit.get())))
    .bind(weight.map(|weight| i16::try_from(weight.get())).transpose().map_err(|source| invalid("invalid weight").with_source(source))?)
    .bind(outbound_proxy.is_some())
    .bind(proxy.as_ref().map(gateway_core::account::OutboundProxy::expose_url))
    .bind(proxy_id)
    .bind(model_access.map(sqlx::types::Json))
    .bind(concurrency_limit.is_some())
    .fetch_one(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("set provider accounts state in admin transaction", source))?;
    let expected = account_ids.iter().collect::<BTreeSet<_>>().len();
    if usize::try_from(updated).ok() == Some(expected) {
        Ok(changed)
    } else {
        Err(StoreError::NotFound {
            source: None,
            entity: ENTITY,
            id: "one or more provider account IDs".to_owned(),
        })
    }
}

async fn update_provider_account_scheduling_ends_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    scheduling_ends_at: Option<Option<DateTime<Utc>>>,
    expected_scheduling_ends_at: Option<Option<DateTime<Utc>>>,
) -> StoreResult<Vec<String>> {
    if scheduling_ends_at.is_none() && expected_scheduling_ends_at.is_none() {
        return Ok(Vec::new());
    }
    // 截止与条件只对单号合同开放，避免一次 batch 写入多个不同预期
    let [account_id] = account_ids else {
        return Err(invalid(
            "scheduling deadline updates require exactly one account ID",
        ));
    };
    let previous = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "select scheduling_ends_at from provider_accounts where id = $1 for update",
    )
    .bind(account_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("set provider account scheduling deadline", source))?;
    let Some(previous) = previous else {
        return Err(StoreError::NotFound {
            source: None,
            entity: ENTITY,
            id: account_id.clone(),
        });
    };
    let extension_guard = expected_scheduling_ends_at.is_some();
    if let Some(expected) = expected_scheduling_ends_at
        && previous != expected
    {
        return Err(StoreError::Conflict {
            source: None,
            entity: ENTITY,
            id: account_id.clone(),
            kind: ConflictKind::StaleRevision,
        });
    }
    let writes_deadline = scheduling_ends_at.is_some();
    let desired = scheduling_ends_at.flatten();
    if !writes_deadline {
        return Ok(Vec::new());
    }
    let deadline_changed = previous != desired;
    let updated = sqlx::query(
        "update provider_accounts set
           scheduling_ends_at = $2::timestamptz,
           updated_at = greatest(now(), updated_at)
         where id = $1
           and not ($3 and $2::timestamptz is not null
                    and scheduling_ends_at is not null
                    and scheduling_ends_at <= clock_timestamp()
                    and $2::timestamptz > scheduling_ends_at)",
    )
    .bind(account_id)
    .bind(desired)
    .bind(extension_guard)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("set provider account scheduling deadline", source))?;
    if updated.rows_affected() != 1 {
        return Err(StoreError::Conflict {
            source: None,
            entity: ENTITY,
            id: account_id.clone(),
            kind: ConflictKind::StaleRevision,
        });
    }
    Ok(if deadline_changed {
        vec!["scheduling_ends_at".to_owned()]
    } else {
        Vec::new()
    })
}

async fn update_provider_account_manual_details_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    supplier: Option<&str>,
    manual_starts_at: Option<Option<DateTime<Utc>>>,
    manual_expires_at: Option<Option<DateTime<Utc>>>,
) -> StoreResult<Vec<String>> {
    if supplier.is_none() && manual_starts_at.is_none() && manual_expires_at.is_none() {
        return Ok(Vec::new());
    }
    let previous = sqlx::query_as::<
        _,
        (
            String,
            Option<String>,
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
        ),
    >(
        "select id, supplier, manual_starts_at, manual_expires_at
         from provider_accounts
         where id = any($1::text[])
         order by id
         for update",
    )
    .bind(account_ids)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("load manual account details", source))?;
    let supplier = supplier.map(str::trim);
    let writes_starts_at = manual_starts_at.is_some();
    let starts_at = manual_starts_at.flatten();
    let writes_expires_at = manual_expires_at.is_some();
    let expires_at = manual_expires_at.flatten();
    let mut changed = BTreeSet::new();
    for (_, previous_supplier, previous_starts_at, previous_expires_at) in previous {
        if let Some(supplier) = supplier {
            let supplier = (!supplier.is_empty()).then_some(supplier);
            if previous_supplier.as_deref() != supplier {
                changed.insert("supplier".to_owned());
            }
        }
        if writes_starts_at && previous_starts_at.as_ref() != starts_at.as_ref() {
            changed.insert("manual_starts_at".to_owned());
        }
        if writes_expires_at && previous_expires_at.as_ref() != expires_at.as_ref() {
            changed.insert("manual_expires_at".to_owned());
        }
    }
    sqlx::query(
        "update provider_accounts set
         supplier = case when $2::text is null then supplier else nullif($2, '') end,
         manual_expires_at = case when $3 then $4::timestamptz else manual_expires_at end,
         manual_starts_at = case when $5 then $6::timestamptz else manual_starts_at end
         where id = any($1::text[])",
    )
    .bind(account_ids)
    .bind(supplier)
    .bind(writes_expires_at)
    .bind(expires_at)
    .bind(writes_starts_at)
    .bind(starts_at)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("update manual account details", source))?;
    Ok(changed.into_iter().collect())
}

pub(crate) async fn delete_provider_accounts_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    scope: &ProviderAccountAdminScope,
    account_ids: &[String],
) -> StoreResult<()> {
    let deleted = sqlx::query_scalar::<_, String>(
        "with deleted as (
           delete from provider_accounts where id = any($1::text[]) and provider_kind = $2 returning id
         ), observations as (
           delete from provider_account_native_refresh_plans where account_id in (select id from deleted)
         ) select id from deleted",
    )
    .bind(account_ids)
    .bind(&scope.provider_kind)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|source| {
        postgres_unavailable("delete provider account in admin transaction", source)
    })?;
    let deleted = deleted.into_iter().collect::<BTreeSet<_>>();
    let expected = account_ids.iter().cloned().collect::<BTreeSet<_>>();
    if deleted == expected {
        Ok(())
    } else {
        Err(invalid(
            "all deleted accounts must exist and match Provider scope",
        ))
    }
}

pub(crate) fn validate_credential_update(update: &ProviderCredentialUpdate) -> StoreResult<()> {
    require_nonempty(ENTITY, "account_id", &update.account_id)?;
    validate_object_size(
        "provider_credentials_json",
        &update.provider_credentials_json,
        CREDENTIALS_MAX_BYTES,
    )?;
    if !update.has_refresh_token && update.next_refresh_at.is_some() {
        return Err(invalid("next_refresh_at requires a refresh token"));
    }
    Ok(())
}

pub(crate) fn validate_admin_account_ids(account_ids: &[String]) -> StoreResult<()> {
    if account_ids.is_empty() || account_ids.len() > MAX_ADMIN_IMPORT_BATCH {
        return Err(invalid(
            "admin account selection must contain between 1 and 200 IDs",
        ));
    }
    let mut unique = BTreeSet::new();
    for account_id in account_ids {
        require_nonempty(ENTITY, "account_id", account_id)?;
        if !unique.insert(account_id.as_str()) {
            return Err(invalid("admin account selection contains duplicate IDs"));
        }
    }
    Ok(())
}

fn validate_batch_update_account_ids(account_ids: &[String]) -> StoreResult<()> {
    const MAX_BATCH_UPDATE_ACCOUNTS: usize = 1000;
    if account_ids.is_empty() || account_ids.len() > MAX_BATCH_UPDATE_ACCOUNTS {
        return Err(invalid(
            "account batch update must contain between 1 and 1000 IDs",
        ));
    }
    let mut unique = BTreeSet::new();
    for account_id in account_ids {
        require_nonempty(ENTITY, "account_id", account_id)?;
        if !unique.insert(account_id.as_str()) {
            return Err(invalid("account batch update contains duplicate IDs"));
        }
    }
    Ok(())
}

pub(super) fn validate_batch_update_group_ids(group_ids: &[AccountGroupId]) -> StoreResult<()> {
    const MAX_BATCH_UPDATE_GROUPS: usize = 1000;
    if group_ids.len() > MAX_BATCH_UPDATE_GROUPS {
        return Err(invalid("account batch update contains too many group IDs"));
    }
    let mut unique = BTreeSet::new();
    if group_ids
        .iter()
        .any(|group_id| !unique.insert(group_id.as_str()))
    {
        return Err(invalid("account batch update contains duplicate group IDs"));
    }
    Ok(())
}

pub(crate) async fn finish_admin_transaction<T>(
    transaction: Transaction<'_, Postgres>,
    result: StoreResult<T>,
    operation: &'static str,
) -> StoreResult<T> {
    match result {
        Ok(value) => {
            transaction
                .commit()
                .await
                .map_err(|source| postgres_unavailable(operation, source))?;
            Ok(value)
        }
        Err(error) => {
            let error = match transaction.rollback().await {
                Ok(()) => error,
                Err(cleanup) => error.with_cleanup(cleanup),
            };
            Err(error)
        }
    }
}

// 授权回执与账号写入需要共享事务；常规导入、刷新和轮换复用同一写入合同
pub(super) async fn import_provider_accounts_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    command: ImportProviderAccounts,
) -> StoreResult<ProviderAccountAdminImport> {
    command.validate()?;
    let revision = bump_config_revision_in_transaction(transaction).await?;
    if let Some(binding) = &command.outbound_proxy {
        let (_, current) = super::super::proxies::resolve_proxy_selection(
            transaction,
            &gateway_admin::model::proxies::AccountProxySelection::Saved(binding.id.clone()),
        )
        .await?;
        if current.as_ref() != Some(&binding.proxy) {
            return Err(StoreError::Conflict {
                source: None,
                entity: "outbound proxy",
                id: binding.id.clone(),
                kind: ConflictKind::StaleRevision,
            });
        }
    }
    let mut account_ids = Vec::with_capacity(command.accounts.len());
    let mut credential_revisions = std::collections::BTreeMap::new();
    let mut created_ids = BTreeSet::new();
    for account in &command.accounts {
        let (id, revision) = upsert_provider_account_in_transaction(transaction, account).await?;
        if revision.get() == 1 {
            created_ids.insert(id.clone());
        }
        credential_revisions.insert(id.clone(), revision);
        account_ids.push(id);
    }
    if let Some(settings) = &command.settings {
        let unique_ids = account_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        update_provider_accounts_scheduling_in_transaction(
            transaction,
            &unique_ids,
            Some(settings.enabled),
            Some(settings.concurrency_limit),
            Some(settings.weight),
            settings.model_access.as_ref(),
            None,
        )
        .await?;
        replace_account_group_assignments_in_transaction(
            transaction,
            &unique_ids,
            &settings.group_ids,
        )
        .await?;
        set_platform_icon(transaction, &unique_ids, settings.platform_icon.as_deref()).await?;
        if let Some(notes) = settings.notes.as_deref() {
            update_provider_account_notes_in_transaction(transaction, &unique_ids, notes).await?;
        }
        if command.accounts.len() == 1
            && let Some(name) = settings
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        {
            update_provider_account_name_in_transaction(transaction, &unique_ids, name).await?;
        }
    }
    append_admin_audit_event_in_transaction(transaction, command.audit, revision).await?;
    Ok(ProviderAccountAdminImport {
        created_ids,
        config_revision: revision,
        account_ids,
        credential_revisions,
    })
}

pub(super) async fn rotate_provider_account_admin_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    command: RotateProviderAccount,
    preserve_name: bool,
) -> StoreResult<ProviderAccountAdminRotation> {
    command.scope.validate()?;
    require_nonempty(ENTITY, "account_id", &command.profile.id)?;
    if let Some(identity) = &command.replacement_identity {
        require_nonempty(ENTITY, "upstream_user_id", identity.upstream_user_id())?;
        if let Some(account_id) = identity.upstream_account_id() {
            require_nonempty(ENTITY, "upstream_account_id", account_id)?;
        }
    }
    if command.profile.id != command.credential.account_id {
        return Err(invalid("rotated profile and credential account IDs differ"));
    }
    validate_credential_update(&command.credential)?;
    if let Some(settings) = &command.settings {
        if settings.account_id != command.profile.id {
            return Err(invalid(
                "rotated credential and account settings IDs differ",
            ));
        }
        validate_batch_update_group_ids(&settings.group_ids)?;
    }
    let config_revision = bump_config_revision_in_transaction(transaction).await?;
    let credential_revision = rotate_provider_account_in_transaction(
        transaction,
        &command.scope,
        &command.profile,
        command.replacement_identity.as_ref(),
        &command.credential,
        preserve_name,
    )
    .await?;
    // 凭据 CAS、普通设置和审计共享事务，任何设置失败都回滚凭据更新
    if let Some(settings) = &command.settings {
        let ids = std::slice::from_ref(&settings.account_id);
        update_provider_accounts_scheduling_in_transaction(
            transaction,
            ids,
            Some(settings.enabled),
            Some(settings.concurrency_limit),
            Some(settings.weight),
            settings.model_access.as_ref(),
            settings.outbound_proxy.as_ref(),
        )
        .await?;
        replace_account_group_assignments_in_transaction(transaction, ids, &settings.group_ids)
            .await?;
        set_platform_icon(transaction, ids, settings.platform_icon.as_deref()).await?;
        if let Some(notes) = settings.notes.as_deref() {
            update_provider_account_notes_in_transaction(transaction, ids, notes).await?;
        }
        if let Some(name) = settings.name.as_deref() {
            update_provider_account_name_in_transaction(transaction, ids, name).await?;
        }
    }
    append_admin_audit_event_in_transaction(transaction, command.audit, config_revision).await?;
    Ok(ProviderAccountAdminRotation {
        config_revision,
        credential_revision,
    })
}

impl PgProviderAccountRepository {
    pub(super) async fn load_account_summaries_in_enabled_groups(
        &self,
        account_ids: &[String],
        group_ids: &[AccountGroupId],
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        if account_ids.is_empty() || group_ids.is_empty() {
            return Ok(Vec::new());
        }
        let group_ids = group_ids
            .iter()
            .map(AccountGroupId::as_str)
            .collect::<Vec<_>>();
        let rows = sqlx::query(concat!(
            "select coalesce(proxy_enabled, true) as outbound_proxy_enabled, coalesce(max_websocket_connections, 0) as outbound_proxy_max_websocket_connections, auto_location, detected_location_json, location_country, location_region, location_city, location_timezone, outbound_proxy_id, outbound_proxy_url, id, provider_kind, name, notes, supplier, manual_starts_at, manual_expires_at, scheduling_ends_at, email, upstream_user_id,
                    upstream_account_id, plan_type, authentication_kind, credential_revision, has_refresh_token,
                    access_token_expires_at, next_refresh_at, enabled, quota_settings, quota_paused, auto_use_quota_credits, concurrency_limit, weight, model_access_json, credential_state,
                    credential_observed_at, quota_access_state, quota_evidence,
                    quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_limit_window_minutes,
                    quota_observed_at, last_error_reason, last_error_message, created_at, updated_at,",
            egress_columns!("provider_accounts.id"), "
               from provider_accounts
               left join (select id as location_proxy_id, enabled as proxy_enabled, max_websocket_connections, auto_location, detected_location_json, location_country, location_region, location_city, location_timezone from outbound_proxies) proxy_location
                 on outbound_proxy_id = location_proxy_id
              where id = any($1::text[]) and exists (
                select 1 from account_group_accounts membership
                join account_groups account_group on account_group.id = membership.account_group_id
                where membership.provider_account_id = provider_accounts.id
                  and account_group.enabled and account_group.id = any($2::text[])
              ) order by id",
        ))
        .bind(account_ids)
        .bind(group_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("load account summaries", source))?;
        rows.into_iter()
            .map(ProviderAccountSummary::try_from)
            .collect()
    }
}

/// 真实请求反馈与互联同步共用额度事实写入，调用方可将其并入已有事务
pub(super) async fn write_quota_access<'e, E>(
    executor: E,
    account_id: &str,
    expected_revision: Revision,
    state: QuotaState,
) -> StoreResult<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    require_nonempty(ENTITY, "account_id", account_id)?;
    let observed_at = state
        .observed_at()
        .map(DateTime::<Utc>::from)
        .ok_or_else(|| invalid("quota access change requires observed_at"))?;
    let result = sqlx::query(
        "update provider_accounts
             set quota_access_observed_at = $3, quota_access_state = $4,
                 quota_evidence = $5, quota_reset_at = $6, quota_limit_window_minutes = $7, quota_exhaustion_deadline = $8,
                 updated_at = greatest(now(), updated_at, $3)
             where id = $1 and credential_revision = $2
               and (quota_access_observed_at is null or quota_access_observed_at <= $3)",
    )
    .bind(account_id)
    .bind(to_i64(expected_revision.get())?)
    .bind(observed_at)
    .bind(state.access().as_str())
    .bind(state.evidence().map(QuotaEvidence::as_str))
    .bind(state.reset_at().map(DateTime::<Utc>::from))
    .bind(state.limit_window_minutes().map(i32::from))
    .bind(state.exhaustion_deadline().map(DateTime::<Utc>::from))
    .execute(executor)
    .await
    .map_err(|source| postgres_unavailable("apply provider quota access", source))?;
    Ok(result.rows_affected() == 1)
}

pub(super) async fn write_quota<'e, E>(
    executor: E,
    account_id: &str,
    expected_revision: Revision,
    observation: &gateway_core::account::QuotaObservation,
    quota: JsonObject,
) -> StoreResult<bool>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    require_nonempty(ENTITY, "account_id", account_id)?;
    validate_object_size("provider_quota_json", &quota, QUOTA_MAX_BYTES)?;
    let state = observation.state;
    let observed_at = DateTime::<Utc>::from(observation.observed_at);
    let access_observed_at = state.observed_at().map(DateTime::<Utc>::from);
    let merge_base = observation.merge_base;
    let result = sqlx::query(
        "update provider_accounts
             set provider_quota_json = $3, quota_observed_at = $4,
                 quota_paused = $10,
                 plan_type = coalesce($9, plan_type),
                 quota_access_state = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $5 else quota_access_state end,
                 quota_evidence = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $6 else quota_evidence end,
                 quota_access_observed_at = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $7 else quota_access_observed_at end,
                 quota_reset_at = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $8 else quota_reset_at end,
                 quota_exhaustion_deadline = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $15 else quota_exhaustion_deadline end,
                 quota_limit_window_minutes = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $14 else quota_limit_window_minutes end,
                 updated_at = greatest(now(), updated_at, $4, $7)
             where id = $1 and credential_revision = $2
               and (quota_observed_at is null or quota_observed_at <= $4)
               and ($11::jsonb is null or (quota_settings = $11 and quota_observed_at is distinct from $4))
               and (not $12 or (quota_observed_at is not distinct from $13 and quota_observed_at is distinct from $4))",
    )
    .bind(account_id)
    .bind(to_i64(expected_revision.get())?)
    .bind(quota.as_value())
    .bind(observed_at)
    .bind(state.access().as_str())
    .bind(state.evidence().map(QuotaEvidence::as_str))
    .bind(access_observed_at)
    .bind(state.reset_at().map(DateTime::<Utc>::from))
    .bind(observation.plan_type.as_deref())
    .bind(observation.quota_pause.as_ref().is_some_and(|d| d.paused))
    .bind(
        observation
            .quota_pause
            .as_ref()
            .map(|d| sqlx::types::Json(&d.limits)),
    )
    .bind(merge_base.is_some())
    .bind(merge_base.and_then(|base| base.observed_at).map(DateTime::<Utc>::from))
    .bind(state.limit_window_minutes().map(i32::from))
    .bind(state.exhaustion_deadline().map(DateTime::<Utc>::from))
    .execute(executor)
    .await
    .map_err(|source| postgres_unavailable("compare and swap provider quota", source))?;
    Ok(result.rows_affected() == 1)
}

impl PgProviderAccountRepository {
    pub(super) async fn apply_provider_account_state_on<'e, E>(
        &self,
        executor: E,
        update: ProviderAccountStateUpdate,
    ) -> StoreResult<(bool, bool)>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        update.validate()?;
        let result = sqlx::query(
            "with previous as (
                 select id, credential_state, last_error_reason, credential_observed_at
                 from provider_accounts
                 where id = $1 and credential_revision = $2
                 for update
             ),
             ranked as (
                 select id,
                   case
                     when credential_state = 'banned' or last_error_reason = 'account_banned' then 3
                     when credential_state = 'invalid'
                       or (credential_state = 'expired' and last_error_reason in ('credential_expired','credential_invalid','account_unverified','upstream_not_found')) then 2
                     when credential_state = 'expired' then 1
                     else 0
                   end as prev_rank
                 from previous
             ),
             new_ranked as (
                 select case
                     when $3 = 'banned' or $5 = 'account_banned' then 3
                     when $3 = 'invalid'
                       or ($3 = 'expired' and $5 in ('credential_expired','credential_invalid','account_unverified','upstream_not_found')) then 2
                     when $3 = 'expired' then 1
                     else 0
                   end as new_rank
             )
             update provider_accounts a
             set credential_state = $3,
                 credential_observed_at = greatest(coalesce(a.credential_observed_at, $4), $4),
                 last_error_reason = $5,
                 last_error_message = $6,
                 updated_at = greatest(now(), a.updated_at, $4)
             from previous p, ranked r, new_ranked n
             where a.id = p.id and r.id = p.id
               and (
                 n.new_rank > r.prev_rank
                 or (n.new_rank = r.prev_rank
                     and (p.credential_observed_at is null or p.credential_observed_at <= $4))
               )
             returning p.credential_state is distinct from $3
                    or p.last_error_reason is distinct from $5 as state_changed",
        )
        .bind(update.account_id)
        .bind(to_i64(update.expected_revision.get())?)
        .bind(update.credential_state.as_str())
        .bind(update.credential_observed_at)
        .bind(update.error_reason.map(AccountErrorReason::as_str))
        .bind(update.message.as_deref())
        .fetch_optional(executor)
        .await
        .map_err(|source| postgres_unavailable("apply provider account state", source))?;
        let Some(row) = result else {
            return Ok((false, false));
        };
        let changed = row
            .try_get::<bool, _>("state_changed")
            .map_err(|source| postgres_unavailable("decode account state change", source))?;
        Ok((true, changed))
    }

    pub(super) fn notify_state_change(&self) {
        if let Some(notifications) = &self.state_notifications {
            notifications.notify();
        }
    }
}
