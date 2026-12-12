//! `gateway-admin` 账号端口的 PostgreSQL adapter

use gateway_admin::model::audit::MutationAuditOperation;
use gateway_admin::ports::store::{
    EgressAccountsPage, EgressAccountsQuery, EgressCommit, EgressReceipt, EgressSettings,
    UpdateEgressSettings,
};
use std::collections::BTreeMap;
use std::sync::Arc;

use gateway_core::provider_ports::ProviderCooldownPort;

use super::*;
use crate::postgres::ObservabilityQueryBudget;

fn credential_export_input(
    record: ProviderAccountRecord,
) -> AdminStoreResult<ProviderExportCredentialInput> {
    Ok(ProviderExportCredentialInput {
        account: admin_account_record(record.summary)?,
        provider_material: ProviderDocument::new(OpaqueProviderData::new(
            record.provider_credentials_json.into_fields(),
        )),
    })
}

fn account_capacity(
    account: &AccountRecord,
    default_concurrency: u64,
    default_concurrency_rules: &gateway_core::account::AccountConcurrencyDefaults,
    in_flight: Option<&BTreeMap<String, u64>>,
) -> gateway_admin::model::accounts::AccountCapacity {
    let global_default = u32::try_from(default_concurrency).unwrap_or(u32::MAX);
    let resolved_default = u64::from(default_concurrency_rules.resolve_u32(
        global_default,
        account.provider_kind.as_str(),
        account.plan_type.as_deref(),
    ));
    gateway_admin::model::accounts::AccountCapacity {
        used_slots: in_flight.map(|counts| counts.get(&account.id).copied().unwrap_or(0)),
        total_slots: account.concurrency_limit.map_or_else(
            || (resolved_default > 0).then_some(resolved_default),
            |limit| Some(u64::from(limit.get())),
        ),
    }
}

/// Admin 账号用例所需的公共账号、留存观测与 revision 事务能力
///
/// 三个 PostgreSQL adapter 都保持私有，调用方只能取得 [`AccountStore`] 暴露的领域能力
#[derive(Clone)]
pub struct PgAdminAccountStore {
    pub(super) pool: PgPool,
    pub(super) accounts: PgProviderAccountRepository,
    observability: PgObservabilityRepository,
    control_plane: PgControlPlaneRepository,
    cooldowns: Option<Arc<dyn ProviderCooldownPort>>,
    query_budget: ObservabilityQueryBudget,
}

impl PgAdminAccountStore {
    #[must_use]
    pub fn new(
        pool: PgPool,
        cooldowns: Option<Arc<dyn ProviderCooldownPort>>,
        query_budget: ObservabilityQueryBudget,
    ) -> Self {
        let accounts = PgProviderAccountRepository::new(pool.clone());
        let accounts = match &cooldowns {
            Some(port) => accounts.with_account_error_protection(port.clone()),
            None => accounts,
        };
        Self {
            pool: pool.clone(),
            accounts,
            observability: PgObservabilityRepository::new(
                pool.clone(),
                None,
                query_budget.clone(),
                None,
            ),
            control_plane: PgControlPlaneRepository::new(pool),
            cooldowns,
            query_budget,
        }
    }

    async fn usage_observations(
        &self,
        range: ObservabilityRange,
        account_ids: &[String],
    ) -> AdminStoreResult<Vec<ProviderAccountUsageObservation>> {
        if account_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut observations = Vec::with_capacity(account_ids.len());
        for account_ids in account_ids.chunks(ADMIN_USAGE_CHUNK_SIZE) {
            let query = ProviderAccountUsageQuery::for_accounts(range, account_ids.to_vec())
                .and_then(ProviderAccountUsageQuery::with_hourly_request_buckets)
                .map_err(|error| admin_store_error(ENTITY, error))?;
            observations.extend(
                self.observability
                    .provider_account_usage(query)
                    .await
                    .map_err(|error| admin_store_error(ENTITY, error))?,
            );
        }
        Ok(observations)
    }

    async fn usage_by_windows(
        &self,
        windows: &[AccountUsageWindowQuery],
    ) -> AdminStoreResult<Vec<AccountUsageWindowResult>> {
        if windows.is_empty() {
            return Ok(Vec::new());
        }
        let account_ids = windows
            .iter()
            .map(|window| window.account_id.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        validate_admin_account_ids(&account_ids)
            .map_err(|error| admin_store_error(ENTITY, error))?;
        for window in windows {
            require_nonempty(ENTITY, "quota window key", &window.key)
                .map_err(|error| admin_store_error(ENTITY, error))?;
            ObservabilityRange::new(window.range.start, window.range.end)
                .map_err(|error| admin_store_error(ENTITY, error))?;
        }
        self.query_budget
            .run(
                &self.pool,
                "load account usage windows",
                |mut connection| async move {
                    crate::postgres::observability::account_usage_windows(&mut connection, windows)
                        .await
                },
            )
            .await
            .map_err(|error| admin_store_error(ENTITY, error))
    }

    async fn required_scope(
        &self,
        account_id: &str,
    ) -> AdminStoreResult<ProviderAccountAdminScope> {
        let record = self
            .accounts
            .load_provider_account(account_id)
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?
            .ok_or_else(|| {
                admin_store_error(
                    ENTITY,
                    StoreError::NotFound {
                        source: None,
                        entity: ENTITY,
                        id: account_id.to_owned(),
                    },
                )
            })?;
        Ok(ProviderAccountAdminScope {
            provider_kind: record.summary.provider_kind,
        })
    }

    async fn commit_prepared_import(
        &self,
        prepared: PreparedCredentialImport,
        settings: Option<AccountImportSettings>,
        context: &MutationContext,
        action: MutationAuditOperation,
        outbound_proxy: Option<gateway_admin::model::proxies::ImportProxyBinding>,
    ) -> AdminStoreResult<CredentialImportResult> {
        let command = prepare_import(prepared, settings, context, action, outbound_proxy)?;
        let imported = self
            .accounts
            .import_provider_accounts(command)
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?;
        import_result(imported)
    }

    async fn commit_prepared_rotation(
        &self,
        prepared: PreparedCredentialRotationFacts,
        settings: Option<UpdateAccount>,
        context: &MutationContext,
        action: MutationAuditOperation,
    ) -> AdminStoreResult<CredentialMutationResult> {
        let account_id = prepared.account_id.clone();
        let command = prepare_rotation(prepared, settings, context, action)?;
        let rotation = self
            .accounts
            .rotate_provider_account(command)
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?;
        rotation_result(rotation, account_id)
    }

    async fn account_groups_by_account(
        &self,
        account_ids: &[String],
    ) -> AdminStoreResult<BTreeMap<String, Vec<AccountGroupRef>>> {
        if account_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let rows = sqlx::query_as::<_, (String, String, String, String, bool)>(
            "select m.provider_account_id, g.id, g.name, g.color, g.enabled
             from account_group_accounts m
             join account_groups g on g.id = m.account_group_id
             where m.provider_account_id = any($1::text[])
             order by m.provider_account_id, g.id",
        )
        .bind(account_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|source| {
            admin_store_error(
                ENTITY,
                postgres_unavailable("load account group references", source),
            )
        })?;
        let mut groups = BTreeMap::<String, Vec<AccountGroupRef>>::new();
        for (account_id, group_id, name, color, enabled) in rows {
            let id = AccountGroupId::new(group_id).map_err(|_| {
                AdminStoreError::new(
                    AdminStoreErrorKind::Invalid,
                    ENTITY,
                    "persisted account group ID is invalid",
                )
            })?;
            groups.entry(account_id).or_default().push(AccountGroupRef {
                id,
                name,
                color: gateway_admin::model::account_groups::AccountGroupColor::parse(&color)
                    .ok_or_else(|| {
                        AdminStoreError::new(
                            AdminStoreErrorKind::Invalid,
                            ENTITY,
                            "persisted account group color is invalid",
                        )
                    })?,
                enabled,
            });
        }
        Ok(groups)
    }
}

#[async_trait]
impl AccountStore for PgAdminAccountStore {
    async fn egress_accounts(
        &self,
        query: EgressAccountsQuery,
    ) -> AdminStoreResult<EgressAccountsPage> {
        egress::list(&self.pool, query).await
    }

    async fn commit_egress(
        &self,
        command: EgressCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<EgressReceipt> {
        egress::commit(&self.pool, command, context).await
    }

    async fn egress_receipt(&self, key: &str) -> AdminStoreResult<Option<EgressReceipt>> {
        egress::receipt(&self.pool, key).await
    }

    async fn egress_settings(&self) -> AdminStoreResult<EgressSettings> {
        egress::settings(&self.pool).await
    }

    async fn update_egress_settings(
        &self,
        command: UpdateEgressSettings,
        context: &MutationContext,
    ) -> AdminStoreResult<(EgressSettings, AdminRevision)> {
        egress::update_settings(&self.pool, command, context).await
    }

    async fn antigravity_health_recheck_candidates(
        &self,
    ) -> AdminStoreResult<Vec<gateway_admin::model::accounts::AntigravityHealthRecheckCandidate>>
    {
        use gateway_admin::model::accounts::AntigravityHealthRecheckCandidate;
        let candidates = async {
            let rows = sqlx::query(
                "select id, credential_revision, credential_observed_at, last_error_reason, last_error_message
                 from provider_accounts
                 where enabled and provider_kind = 'antigravity' and authentication_kind = 'oauth'
                   and ((credential_state = 'banned' and last_error_reason = 'account_banned')
                     or (credential_state = 'invalid' and last_error_reason in ('account_unverified','upstream_not_found')))",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("list Antigravity health rechecks", source))?;
            rows.iter().map(|row| {
                let id = CoreProviderAccountId::new(rows::get::<String>(row, "id")?)
                    .map_err(|source| invalid("invalid account id").with_source(source))?;
                let revision = CoreCredentialRevision::new(to_u64(rows::get(row, "credential_revision")?)?)
                    .map_err(|source| invalid("invalid credential revision").with_source(source))?;
                let reason = rows::parse_error_reason(rows::get(row, "last_error_reason")?)?
                    .ok_or_else(|| invalid("missing health reason"))?;
                Ok(AntigravityHealthRecheckCandidate {
                    account_id: id, revision, reason,
                    message: rows::get(row, "last_error_message")?,
                    marked_at: rows::get::<DateTime<Utc>>(row, "credential_observed_at")?.into(),
                })
            }).collect::<StoreResult<_>>()
        }.await;
        candidates.map_err(|error| admin_store_error(ENTITY, error))
    }

    async fn clear_antigravity_health_after_probe(
        &self,
        candidate: &gateway_admin::model::accounts::AntigravityHealthRecheckCandidate,
        observed_at: std::time::SystemTime,
    ) -> AdminStoreResult<bool> {
        self.accounts
            .clear_antigravity_health(
                &candidate.account_id,
                candidate.revision,
                candidate.reason,
                observed_at,
            )
            .await
            .map_err(|_| {
                AdminStoreError::new(
                    AdminStoreErrorKind::Unavailable,
                    ENTITY,
                    "Antigravity health clear failed",
                )
            })
    }

    async fn native_refresh_group_candidates(
        &self,
        command: &gateway_admin::model::accounts::NativeRefreshGroupMove,
    ) -> AdminStoreResult<Vec<gateway_admin::model::accounts::NativeRefreshGroupCandidate>> {
        super::refresh_groups::candidates(&self.pool, command).await
    }

    async fn move_native_refresh_group_member(
        &self,
        command: &gateway_admin::model::accounts::NativeRefreshGroupMove,
        candidate: &gateway_admin::model::accounts::NativeRefreshGroupCandidate,
        context: &MutationContext,
    ) -> AdminStoreResult<Option<AdminRevision>> {
        super::refresh_groups::move_member(&self.pool, command, candidate, context).await
    }

    async fn load_account_record(
        &self,
        account_id: &CoreProviderAccountId,
    ) -> AdminStoreResult<Option<AccountRecord>> {
        self.accounts
            .list_provider_account_summaries(None, true, Some(&[account_id.as_str()]), None)
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?
            .pop()
            .map(admin_account_record)
            .transpose()
    }

    async fn load_accounts_in_enabled_groups(
        &self,
        account_ids: &[CoreProviderAccountId],
        group_ids: &[AccountGroupId],
    ) -> AdminStoreResult<Vec<gateway_admin::model::accounts::AccountRecord>> {
        let ids = account_ids
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>();
        let records = self
            .accounts
            .load_account_summaries_in_enabled_groups(&ids, group_ids)
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?;
        records.into_iter().map(admin_account_record).collect()
    }

    async fn account_exists(&self, account_id: &str) -> AdminStoreResult<bool> {
        sqlx::query_scalar("select exists(select 1 from provider_accounts where id = $1)")
            .bind(account_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|source| {
                admin_store_error(
                    ENTITY,
                    postgres_unavailable("check account existence", source),
                )
            })
    }

    async fn list_plugin_accounts(
        &self,
        query: PluginAccountListQuery,
    ) -> AdminStoreResult<PluginAccountPage> {
        let limit = i64::from(query.limit.get());
        let mut accounts = self
            .accounts
            .list_plugin_accounts(
                query.provider_kind.as_ref().map(ProviderKind::as_str),
                query.cursor.as_ref().map(CoreProviderAccountId::as_str),
                limit + 1,
            )
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?;
        let has_more = accounts.len() > usize::from(query.limit.get());
        if has_more {
            accounts.pop();
        }
        let next_cursor = has_more
            .then(|| accounts.last().map(|account| account.id.clone()))
            .flatten()
            .map(CoreProviderAccountId::new)
            .transpose()
            .map_err(|_| {
                AdminStoreError::new(
                    AdminStoreErrorKind::Invalid,
                    ENTITY,
                    "plugin account cursor is invalid",
                )
            })?;
        let account_ids = accounts
            .iter()
            .map(|account| account.id.clone())
            .collect::<Vec<_>>();
        let mut groups_by_account = self.account_groups_by_account(&account_ids).await?;
        Ok(PluginAccountPage {
            accounts: accounts
                .into_iter()
                .map(|summary| {
                    let mut account = admin_account_record(summary)?;
                    account.groups = groups_by_account.remove(&account.id).unwrap_or_default();
                    Ok(account)
                })
                .collect::<AdminStoreResult<_>>()?,
            next_cursor,
        })
    }

    async fn list_accounts(
        &self,
        query: AdminAccountListQuery,
        runtime: gateway_admin::model::accounts::AccountRuntimeSnapshot,
    ) -> AdminStoreResult<AccountPage> {
        if query.page == 0 {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                "page number must be positive",
            ));
        }
        let now = Utc::now();
        let now_system_time = std::time::SystemTime::from(now);
        let active_rate_limited_ids = runtime
            .cooldown
            .iter()
            .filter(|(_, cooldown)| cooldown.is_active(now_system_time))
            .map(|(account_id, _)| account_id.clone())
            .collect::<Vec<_>>();
        let active_model_revisions = runtime
            .model_cooldowns
            .iter()
            .flat_map(|(account, models)| {
                models
                    .iter()
                    .filter(|model| model.until() > now_system_time)
                    .filter_map(|model| {
                        i64::try_from(model.credential_revision().get())
                            .ok()
                            .map(|revision| (account.clone(), revision))
                    })
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let page = load_admin_account_page(
            &self.pool,
            &self.query_budget,
            &query,
            now,
            active_rate_limited_ids,
            active_model_revisions,
        )
        .await?;
        let item_ids = page
            .accounts
            .iter()
            .map(|(account, _)| account.id.clone())
            .collect::<Vec<_>>();
        let mut groups_by_account = self.account_groups_by_account(&item_ids).await?;
        let items = page
            .accounts
            .into_iter()
            .map(|(summary, platform_icon)| {
                let account_id = summary.id.clone();
                let (projection, model_cooldowns) =
                    super::runtime::account_directory_projection(&summary, now.into(), &runtime);
                let mut account = admin_account_record(summary)?;
                account.groups = groups_by_account.remove(&account_id).unwrap_or_default();
                Ok(AccountPageItem {
                    model_cooldowns,
                    platform_icon,
                    protection_rules: runtime
                        .protection_rules
                        .get(&account.id)
                        .cloned()
                        .unwrap_or_default(),
                    capacity: account_capacity(
                        &account,
                        page.default_concurrency,
                        &page.default_concurrency_rules,
                        runtime.in_flight.as_ref(),
                    ),
                    account,
                    projection,
                })
            })
            .collect::<AdminStoreResult<Vec<_>>>()?;
        Ok(AccountPage {
            config_revision: page.config_revision,
            items,
            total: page.total,
            summary: page.summary,
        })
    }

    async fn load_account(
        &self,
        account_id: &str,
        runtime: gateway_admin::model::accounts::AccountRuntimeSnapshot,
    ) -> AdminStoreResult<Option<AccountPageItem>> {
        let record = self
            .accounts
            .load_provider_account(account_id)
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?;
        let Some(record) = record else {
            return Ok(None);
        };
        let now = Utc::now();
        let (projection, model_cooldowns) =
            super::runtime::account_directory_projection(&record.summary, now.into(), &runtime);
        let account_id = record.summary.id.clone();
        let mut groups = self
            .account_groups_by_account(std::slice::from_ref(&account_id))
            .await?;
        let mut account = admin_account_record(record.summary)?;
        account.groups = groups.remove(&account_id).unwrap_or_default();
        let (default_concurrency, default_concurrency_rules, platform_icon): (
            i64,
            sqlx::types::Json<gateway_core::account::AccountConcurrencyDefaults>,
            Option<String>,
        ) = sqlx::query_as(
            "select s.max_concurrent_per_account, s.default_concurrency_rules_json, (select a.platform_icon from provider_accounts a where a.id = $1) from runtime_settings s where s.id = 1",
        )
        .bind(&account_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|source| {
            admin_store_error(
                ENTITY,
                postgres_unavailable("load account concurrency", source),
            )
        })?;
        let default_concurrency = u64::try_from(default_concurrency).map_err(|_| {
            AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                "invalid default account concurrency",
            )
        })?;
        let default_concurrency_rules = default_concurrency_rules.0.normalized().map_err(|_| {
            AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                "invalid default concurrency rules",
            )
        })?;
        Ok(Some(AccountPageItem {
            model_cooldowns,
            platform_icon,
            protection_rules: runtime
                .protection_rules
                .get(&account_id)
                .cloned()
                .unwrap_or_default(),
            capacity: account_capacity(
                &account,
                default_concurrency,
                &default_concurrency_rules,
                runtime.in_flight.as_ref(),
            ),
            account,
            projection,
        }))
    }

    async fn load_account_usage(
        &self,
        range: TimeRange,
        account_ids: &[String],
    ) -> AdminStoreResult<Vec<AccountUsage>> {
        let range = ObservabilityRange::new(range.start, range.end)
            .map_err(|error| admin_store_error(ENTITY, error))?;
        Ok(self
            .usage_observations(range, account_ids)
            .await?
            .into_iter()
            .map(admin_account_usage)
            .collect())
    }

    async fn load_account_usage_by_windows(
        &self,
        windows: &[AccountUsageWindowQuery],
    ) -> AdminStoreResult<Vec<AccountUsageWindowResult>> {
        self.usage_by_windows(windows).await
    }

    async fn quota_documents(
        &self,
        account: &gateway_core::account::ProviderAccountId,
        provider: &gateway_core::routing::ProviderKind,
        created_at: chrono::DateTime<chrono::Utc>,
        range: gateway_admin::model::observability::TimeRange,
        before: Option<&gateway_admin::model::quota_history::QuotaHistoryCursor>,
    ) -> AdminStoreResult<gateway_admin::model::quota_history::QuotaDocumentPage> {
        super::quota::documents(
            &self.pool,
            &self.query_budget,
            account,
            provider,
            created_at,
            range,
            before,
        )
        .await
    }

    async fn load_quota_forecast_history(
        &self,
        window: &AccountUsageWindowQuery,
    ) -> AdminStoreResult<gateway_admin::model::quota_forecast::QuotaForecastHistory> {
        super::quota::load_history(&self.pool, &self.query_budget, window).await
    }

    async fn credential_details(
        &self,
        provider_kind: &ProviderKind,
        account_id: &CoreProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>> {
        let (control_plane, account) = futures::try_join!(
            self.control_plane.load_control_plane(),
            self.accounts.load_provider_account(account_id.as_str()),
        )
        .map_err(|error| admin_store_error(ENTITY, error))?;
        account
            .filter(|record| record.summary.provider_kind == provider_kind.as_str())
            .map(|record| {
                Ok(CredentialDetails {
                    config_revision: admin_revision(control_plane.settings.config_revision)?,
                    credential: admin_account_record(record.summary)?,
                })
            })
            .transpose()
    }

    async fn credential_details_by_id(
        &self,
        account_id: &CoreProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>> {
        let (control_plane, account) = futures::try_join!(
            self.control_plane.load_control_plane(),
            self.accounts.load_provider_account(account_id.as_str()),
        )
        .map_err(|error| admin_store_error(ENTITY, error))?;
        account
            .map(|record| {
                Ok(CredentialDetails {
                    config_revision: admin_revision(control_plane.settings.config_revision)?,
                    credential: admin_account_record(record.summary)?,
                })
            })
            .transpose()
    }

    async fn credential_export_scopes(
        &self,
        account_ids: &[CoreProviderAccountId],
    ) -> AdminStoreResult<BTreeMap<String, CredentialExportScope>> {
        let ids = account_ids
            .iter()
            .map(CoreProviderAccountId::as_str)
            .collect::<Vec<_>>();
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "select id, provider_kind, authentication_kind from provider_accounts where id = any($1::text[])",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|source| {
            admin_store_error(ENTITY, postgres_unavailable("read credential export scopes", source))
        })?;
        rows.into_iter()
            .map(|(id, kind, authentication_kind)| {
                let provider_kind = ProviderKind::new(kind).map_err(|source| {
                    admin_store_error(
                        ENTITY,
                        invalid("persisted Provider kind is invalid").with_source(source),
                    )
                })?;
                Ok((
                    id,
                    CredentialExportScope {
                        provider_kind,
                        authentication_kind,
                    },
                ))
            })
            .collect()
    }

    async fn load_credentials_for_export(
        &self,
        provider_kind: &ProviderKind,
        accounts: &[(CoreProviderAccountId, String)],
    ) -> AdminStoreResult<Vec<ProviderExportCredentialInput>> {
        let ids = accounts
            .iter()
            .map(|(id, _)| id.as_str().to_owned())
            .collect::<Vec<_>>();
        validate_admin_account_ids(&ids).map_err(|error| admin_store_error(ENTITY, error))?;
        let kinds = accounts
            .iter()
            .map(|(_, kind)| kind.as_str())
            .collect::<Vec<_>>();
        let records = self
            .accounts
            .load_export_records(provider_kind.as_str(), &ids, Some(&kinds))
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?;
        if records.len() != ids.len() {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::NotFound,
                ENTITY,
                "one or more credentials are missing or outside the verified export scope",
            ));
        }
        records.into_iter().map(credential_export_input).collect()
    }

    async fn load_credential_for_plugin(
        &self,
        account_id: &CoreProviderAccountId,
    ) -> AdminStoreResult<Option<ProviderExportCredentialInput>> {
        self.accounts
            .load_provider_account(account_id.as_str())
            .await
            .map_err(|error| admin_store_error(ENTITY, error))?
            .map(credential_export_input)
            .transpose()
    }

    async fn commit_credential_import(
        &self,
        command: CredentialImportCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialImportResult> {
        let result = self
            .commit_prepared_import(
                command.prepared,
                command.settings,
                context,
                MutationAuditOperation::ProviderAccountImportDocument,
                command.outbound_proxy,
            )
            .await?;
        Ok(result)
    }

    async fn commit_authorization(
        &self,
        command: AuthorizationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::provider_credentials::AuthorizationCommitResult>
    {
        self.commit_authorization_once(command, context).await
    }

    async fn authorization_receipt(
        &self,
        key: &gateway_admin::model::provider_credentials::AuthorizationReceiptKey,
    ) -> AdminStoreResult<Option<CredentialMutationResult>> {
        self.load_authorization_receipt(key).await
    }

    async fn commit_credential_rotation(
        &self,
        command: CredentialRotationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult> {
        self.commit_prepared_rotation(
            command.prepared,
            command.settings,
            context,
            MutationAuditOperation::ProviderAccountRotateCredential,
        )
        .await
    }

    async fn commit_credential_refresh(
        &self,
        command: CredentialRotationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult> {
        if command.settings.is_some() {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                "credential refresh cannot change account settings",
            ));
        }
        self.commit_prepared_rotation(
            command.prepared,
            None,
            context,
            MutationAuditOperation::ProviderAccountRefreshCredential,
        )
        .await
    }

    async fn update_account(
        &self,
        command: UpdateAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult> {
        let account_id = CoreProviderAccountId::new(command.account_id.clone()).map_err(|_| {
            AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                "invalid provider account ID",
            )
        })?;
        let mut changed_fields = vec![
            "enabled".to_owned(),
            "concurrency_limit".to_owned(),
            "weight".to_owned(),
            "groups".to_owned(),
        ];
        if command.model_access.is_some() {
            changed_fields.push("model_access".to_owned());
        }
        if command.outbound_proxy.is_some() {
            changed_fields.push("outbound_proxy".to_owned());
        }
        if command.supplier.is_some() {
            changed_fields.push("supplier".to_owned());
        }
        if command.manual_starts_at.is_some() {
            changed_fields.push("manual_starts_at".to_owned());
        }
        if command.manual_expires_at.is_some() {
            changed_fields.push("manual_expires_at".to_owned());
        }
        if command.platform_icon.is_some() {
            changed_fields.push("platform_icon".to_owned());
        }
        if command.notes.is_some() {
            changed_fields.push("notes".to_owned());
        }
        if command.name.is_some() {
            changed_fields.push("name".to_owned());
        }
        let config_revision = self
            .accounts
            .batch_update_provider_accounts_admin(BatchUpdateProviderAccountsAdmin {
                account_ids: vec![command.account_id.clone()],
                pauses: Default::default(),
                quota_settings: None,
                auto_use_quota_credits: None,
                name: command.name,
                platform_icon: command.platform_icon,
                notes: command.notes,
                supplier: command.supplier,
                manual_starts_at: command.manual_starts_at,
                manual_expires_at: command.manual_expires_at,
                scheduling_ends_at: None,
                expected_scheduling_ends_at: None,
                enabled: Some(command.enabled),
                concurrency_limit: Some(command.concurrency_limit),
                weight: Some(command.weight),
                model_access: command.model_access,
                group_ids: Some(command.group_ids),
                outbound_proxy: command.outbound_proxy,
                audit: mutation_audit(
                    context,
                    MutationAuditOperation::ProviderAccountUpdate,
                    &command.account_id,
                    changed_fields,
                ),
            })
            .await
            .map_err(|error| admin_store_error(ENTITY, error))
            .and_then(admin_revision)?;
        Ok(AccountUpdateResult {
            config_revision,
            account_id,
        })
    }

    async fn recover_account(
        &self,
        account_id: &CoreProviderAccountId,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult> {
        if let Some(cooldowns) = self.cooldowns.as_deref() {
            cooldowns.clear_all(account_id).await.map_err(|_| {
                AdminStoreError::new(
                    AdminStoreErrorKind::Unavailable,
                    ENTITY,
                    "provider account cooldown cleanup failed",
                )
            })?;
        }
        let config_revision = self
            .accounts
            .recover_provider_account_admin(RecoverProviderAccount {
                account_id: account_id.as_str().to_owned(),
                audit: mutation_audit(
                    context,
                    MutationAuditOperation::ProviderAccountRecover,
                    account_id.as_str(),
                    vec!["status".to_owned(), "quota".to_owned()],
                ),
            })
            .await
            .map_err(|error| admin_store_error(ENTITY, error))
            .and_then(admin_revision)?;
        Ok(AccountUpdateResult {
            config_revision,
            account_id: account_id.clone(),
        })
    }

    async fn batch_update_accounts(
        &self,
        command: BatchUpdateAccounts,
        pauses: gateway_admin::model::accounts::PreparedQuotaPauses,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountsUpdateResult> {
        let account_ids = command
            .account_ids
            .iter()
            .map(|id| {
                CoreProviderAccountId::new(id.clone()).map_err(|_| {
                    AdminStoreError::new(
                        AdminStoreErrorKind::Invalid,
                        ENTITY,
                        "invalid provider account ID",
                    )
                })
            })
            .collect::<AdminStoreResult<Vec<_>>>()?;
        let audit_target = if command.account_ids.len() == 1 {
            command.account_ids[0].clone()
        } else {
            "provider_accounts".to_owned()
        };
        let mut changed_fields = Vec::new();
        for (changed, field) in [
            (command.quota_settings.is_some(), "quota_settings"),
            (
                command.auto_use_quota_credits.is_some(),
                "auto_use_quota_credits",
            ),
            (command.enabled.is_some(), "enabled"),
            (command.concurrency_limit.is_some(), "concurrency_limit"),
            (command.weight.is_some(), "weight"),
            (command.group_ids.is_some(), "groups"),
        ] {
            if changed {
                changed_fields.push(field.to_owned());
            }
        }
        if command.model_access.is_some() {
            changed_fields.push("model_access".to_owned());
        }
        if command.outbound_proxy.is_some() {
            changed_fields.push("outbound_proxy".to_owned());
        }
        if command.scheduling_ends_at.is_some() {
            changed_fields.push("scheduling_ends_at".to_owned());
        }
        let config_revision = self
            .accounts
            .batch_update_provider_accounts_admin(BatchUpdateProviderAccountsAdmin {
                supplier: None,
                manual_starts_at: None,
                manual_expires_at: None,
                scheduling_ends_at: command.scheduling_ends_at,
                expected_scheduling_ends_at: command.expected_scheduling_ends_at,
                account_ids: command.account_ids,
                pauses,
                quota_settings: command.quota_settings,
                auto_use_quota_credits: command.auto_use_quota_credits,
                name: None,
                platform_icon: None,
                notes: None,
                enabled: command.enabled,
                concurrency_limit: command.concurrency_limit,
                weight: command.weight,
                model_access: command.model_access,
                group_ids: command.group_ids,
                outbound_proxy: command.outbound_proxy,
                audit: mutation_audit(
                    context,
                    MutationAuditOperation::ProviderAccountBatchUpdate,
                    &audit_target,
                    changed_fields,
                ),
            })
            .await
            .map_err(|error| admin_store_error(ENTITY, error))
            .and_then(admin_revision)?;
        Ok(AccountsUpdateResult {
            config_revision,
            account_ids,
        })
    }

    async fn delete_accounts(
        &self,
        command: DeleteAccounts,
        context: &MutationContext,
    ) -> AdminStoreResult<AdminRevision> {
        let first_account_id = command.account_ids.first().ok_or_else(|| {
            AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                "account deletion requires at least one account ID",
            )
        })?;
        let scope = self.required_scope(first_account_id).await?;
        let audit_target = if command.account_ids.len() == 1 {
            first_account_id.clone()
        } else {
            "provider_accounts".to_owned()
        };
        self.accounts
            .delete_provider_accounts_admin(DeleteProviderAccounts {
                scope,
                account_ids: command.account_ids,
                audit: mutation_audit(
                    context,
                    MutationAuditOperation::ProviderAccountDelete,
                    &audit_target,
                    Vec::new(),
                ),
            })
            .await
            .map_err(|error| admin_store_error(ENTITY, error))
            .and_then(admin_revision)
    }

    async fn record_credential_export(
        &self,
        account_ids: &[CoreProviderAccountId],
        context: &MutationContext,
    ) -> AdminStoreResult<()> {
        let ids = account_ids
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>();
        validate_admin_account_ids(&ids).map_err(|error| admin_store_error(ENTITY, error))?;
        let mut transaction = self.accounts.pool.begin().await.map_err(|source| {
            admin_store_error(
                ENTITY,
                postgres_unavailable("begin credential export audit", source),
            )
        })?;
        let result = async {
            // 凭据序列化后重新确认账号存在，并阻止删除越过本次审计提交
            let (revision, locked_ids): (i64, Vec<String>) = sqlx::query_as(
                "select config_revision, array(
                    select id from provider_accounts where id = any($1::text[]) order by id for key share
                 ) from runtime_settings where id = 1",
            )
            .bind(&ids)
            .fetch_one(&mut *transaction)
            .await
            .map_err(|source| postgres_unavailable("lock audited credential export accounts", source))?;
            let found = locked_ids.into_iter().collect::<BTreeSet<_>>();
            if let Some(id) = ids.iter().find(|id| !found.contains(*id)) {
                return Err(StoreError::NotFound {
                    entity: ENTITY,
                    id: id.clone(),
                    source: None,
                });
            }
            let events = ids
                .iter()
                .map(|id| {
                    let mut event = mutation_audit(
                        context,
                        MutationAuditOperation::ProviderAccountExportCredentials,
                        id,
                        Vec::new(),
                    );
                    event.config_revision = Some(revision);
                    event
                })
                .collect::<Vec<_>>();
            crate::postgres::insert_admin_audit_events(&mut *transaction, &events).await
        }
        .await;
        finish_admin_transaction(transaction, result, "credential export audit")
            .await
            .map_err(|error| admin_store_error(ENTITY, error))
    }
}

pub(super) fn prepare_import(
    prepared: PreparedCredentialImport,
    settings: Option<AccountImportSettings>,
    context: &MutationContext,
    action: MutationAuditOperation,
    outbound_proxy: Option<gateway_admin::model::proxies::ImportProxyBinding>,
) -> AdminStoreResult<ImportProviderAccounts> {
    let provider_kind = prepared.provider_kind.as_str().to_owned();
    let accounts = prepared
        .credentials
        .into_iter()
        .map(prepared_account)
        .collect::<StoreResult<Vec<_>>>()
        .map_err(|error| admin_store_error(ENTITY, error))?;
    let mut changed_fields = vec!["credentials".to_owned()];
    if settings
        .as_ref()
        .is_some_and(|settings| settings.model_access.is_some())
        || accounts
            .iter()
            .any(|account| account.model_access.is_some())
    {
        changed_fields.push("model_access".to_owned());
    }
    if let Some(settings) = &settings {
        changed_fields
            .extend(["enabled", "concurrency_limit", "weight", "group_ids"].map(str::to_owned));
        if settings.platform_icon.is_some() {
            changed_fields.push("platform_icon".to_owned());
        }
        if settings.notes.is_some() {
            changed_fields.push("notes".to_owned());
        }
        if accounts.len() == 1
            && settings
                .name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty())
        {
            changed_fields.push("name".to_owned());
        }
    }
    Ok(ImportProviderAccounts {
        settings,
        outbound_proxy,
        scope: ProviderAccountAdminScope {
            provider_kind: provider_kind.clone(),
        },
        accounts,
        audit: mutation_audit(context, action, &provider_kind, changed_fields),
    })
}

pub(super) fn import_result(
    imported: ProviderAccountAdminImport,
) -> AdminStoreResult<CredentialImportResult> {
    let credential_ids = imported
        .account_ids
        .into_iter()
        .map(|id| {
            CoreProviderAccountId::new(id).map_err(|_| {
                AdminStoreError::new(
                    AdminStoreErrorKind::Unavailable,
                    ENTITY,
                    "provider account import returned an invalid account ID",
                )
            })
        })
        .collect::<AdminStoreResult<Vec<_>>>()?;
    let created_ids = credential_ids
        .iter()
        .filter(|id| imported.created_ids.contains(id.as_str()))
        .cloned()
        .collect();
    Ok(CredentialImportResult {
        config_revision: admin_revision(imported.config_revision)?,
        credential_ids,
        created_ids,
    })
}

pub(super) fn authorization_import_result(
    imported: ProviderAccountAdminImport,
) -> AdminStoreResult<CredentialMutationResult> {
    let [id]: [String; 1] = imported.account_ids.try_into().map_err(|_| {
        AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            ENTITY,
            "authorization must return one account",
        )
    })?;
    let revision = imported.credential_revisions.get(&id).ok_or_else(|| {
        AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            ENTITY,
            "authorization credential revision is missing",
        )
    })?;
    Ok(CredentialMutationResult {
        config_revision: admin_revision(imported.config_revision)?,
        account_id: CoreProviderAccountId::new(id).map_err(|_| {
            AdminStoreError::new(
                AdminStoreErrorKind::Unavailable,
                ENTITY,
                "authorization returned an invalid account ID",
            )
        })?,
        credential_revision: Some(admin_revision(*revision)?),
    })
}

pub(super) fn prepare_rotation(
    prepared: PreparedCredentialRotationFacts,
    settings: Option<UpdateAccount>,
    context: &MutationContext,
    action: MutationAuditOperation,
) -> AdminStoreResult<RotateProviderAccount> {
    let account_id = prepared.account_id.clone();
    let scope = ProviderAccountAdminScope {
        provider_kind: prepared.provider_kind.as_str().to_owned(),
    };
    let mut changed_fields = vec!["credentials".to_owned()];
    if let Some(settings) = &settings {
        changed_fields
            .extend(["enabled", "concurrency_limit", "weight", "groups"].map(str::to_owned));
        if settings.model_access.is_some() {
            changed_fields.push("model_access".to_owned());
        }
        if settings.outbound_proxy.is_some() {
            changed_fields.push("outbound_proxy".to_owned());
        }
        if settings.platform_icon.is_some() {
            changed_fields.push("platform_icon".to_owned());
        }
        if settings.notes.is_some() {
            changed_fields.push("notes".to_owned());
        }
        if settings.name.is_some() {
            changed_fields.push("name".to_owned());
        }
    }
    Ok(RotateProviderAccount {
        settings,
        scope,
        profile: UpdateProviderAccount {
            id: account_id.as_str().to_owned(),
            name: prepared.name,
            email: prepared.email,
            plan_type: prepared.plan_type,
        },
        replacement_identity: prepared.replacement_identity,
        credential: ProviderCredentialUpdate {
            account_id: account_id.as_str().to_owned(),
            expected_revision: store_revision(prepared.expected_credential_revision)?,
            provider_credentials_json: provider_document_json(prepared.provider_material)
                .map_err(|error| admin_store_error(ENTITY, error))?,
            has_refresh_token: prepared.has_refresh_token,
            access_token_expires_at: prepared.access_token_expires_at,
            next_refresh_at: prepared.next_refresh_at,
            preserve_profile: prepared.preserve_profile,
            preserve_catalog_etag: prepared.preserve_catalog_etag,
            preserve_credential_state: prepared.preserve_credential_state,
            preserve_access_token_expiry: prepared.preserve_access_token_expiry,
            native_refresh_plan: if action
                == MutationAuditOperation::ProviderAccountRefreshCredential
            {
                prepared.native_refresh_plan
            } else {
                None
            },
        },
        audit: mutation_audit(context, action, account_id.as_str(), changed_fields),
    })
}

pub(super) fn rotation_result(
    rotation: ProviderAccountAdminRotation,
    account_id: CoreProviderAccountId,
) -> AdminStoreResult<CredentialMutationResult> {
    Ok(CredentialMutationResult {
        config_revision: admin_revision(rotation.config_revision)?,
        account_id,
        credential_revision: Some(admin_revision(rotation.credential_revision)?),
    })
}
