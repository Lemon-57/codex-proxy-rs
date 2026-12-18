//! 统一账号目录与原生 Provider 分派

mod reset_credit_automation;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use async_trait::async_trait;
use chrono::Utc;
use futures::StreamExt as _;
use gateway_core::{
    account::{ProviderAccountId, duty::ScheduleDuty},
    engine::probe::{AccountProbe, AccountProbeRequest, AccountProbeTarget},
    routing::{ProviderKind, UpstreamModelId},
    runtime::SnapshotControl,
};

use crate::{
    model::{
        AdminError, MutationContext, Revision,
        account_groups::AccountGroupRef,
        accounts::{
            AccountConnectionTestEvent, AccountConnectionTestEventStream, AccountListQuery,
            AccountPage, AccountPageItem, AccountUpdateResult, AccountUsage,
            AccountUsageWindowQuery, AccountsUpdateResult, BatchUpdateAccounts,
            NativeRefreshGroupMove, UpdateAccount,
        },
        client_keys::ClientKeyBudgetReference,
        observability::TimeRange,
        provider_credentials::{
            AccountDirectoryItem, AccountDirectoryPage, AccountExportBundle, AccountPersonalInfo,
            AccountRefreshResult, AccountUsageLookback, AccountUsagePeriod,
            ConsumeProviderResetCredit, PrepareCredentialRefresh, ProviderModelCatalogDocument,
            ProviderModels, ProviderProfileAvatar, ProviderQuota, ProviderQuotaReadRequest,
            ProviderQuotaRequest, ProviderQuotaWindow, ProviderResetCreditResult,
            ProviderResetCredits, QuotaLocalUsageAttribution,
        },
        quota_forecast::{
            AccountQuotaForecastReport, account_quota_forecasts, quota_forecast_source_window,
        },
        quota_forecast::{QuotaForecastPoint, select_forecast_sample},
    },
    ports::{
        provider::{AccountFactsChange, ProviderAdmin, ProviderAdminRegistry},
        store::{
            AccountListContext, AccountRuntimeStore, AccountStore, EgressAccountsPage,
            EgressAccountsQuery, EgressCommitInput, EgressReceipt, EgressSettings,
            UpdateEgressSettings,
        },
    },
};

use super::{
    commit_credential_refresh, map_provider_error, map_store_error,
    peer_link::upstream::account_capabilities, publish_account_changes, publish_committed,
    validate_prepared_rotation,
};

const CONNECTION_TEST_INPUT: &str = "Reply with exactly OK.";

// 即使所选窗口内还没有请求，也需要把统计周期传给账号目录
type SelectedUsage = (Option<AccountUsage>, AccountUsagePeriod);

/// 统一账号页消费的服务
#[async_trait]
pub trait AccountsService: Send + Sync {
    async fn egress_accounts(
        &self,
        query: EgressAccountsQuery,
    ) -> Result<EgressAccountsPage, AdminError>;

    async fn commit_egress(
        &self,
        input: EgressCommitInput,
        context: &MutationContext,
    ) -> Result<EgressReceipt, AdminError>;

    async fn egress_receipt(&self, key: &str) -> Result<EgressReceipt, AdminError>;

    async fn egress_settings(&self) -> Result<EgressSettings, AdminError>;

    async fn update_egress_settings(
        &self,
        command: UpdateEgressSettings,
        context: &MutationContext,
    ) -> Result<EgressSettings, AdminError>;

    async fn move_native_refresh_group_member(
        &self,
        _context: &MutationContext,
        _command: NativeRefreshGroupMove,
    ) -> Result<bool, AdminError> {
        Err(AdminError::internal("原生刷新归组不可用"))
    }

    async fn concurrency(
        &self,
        account_id: ProviderAccountId,
        page: u32,
        page_size: u32,
    ) -> Result<crate::model::accounts::AccountConcurrencyPage, AdminError>;

    async fn list(&self, query: AccountListQuery) -> Result<AccountDirectoryPage, AdminError>;

    async fn overload_expiries(
        &self,
    ) -> Result<BTreeMap<String, chrono::DateTime<Utc>>, AdminError>;

    async fn reauth_page(
        &self,
        query: AccountListQuery,
    ) -> Result<(AccountPage, BTreeMap<String, chrono::DateTime<Utc>>), AdminError>;

    /// 账号状态及额度窗口，省去并发和本地用量统计
    async fn status_page(
        &self,
        query: AccountListQuery,
    ) -> Result<(AccountPage, Vec<ProviderQuota>), AdminError>;

    async fn export(
        &self,
        context: &MutationContext,
        account_ids: Vec<ProviderAccountId>,
    ) -> Result<AccountExportBundle, AdminError>;

    async fn refresh(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError>;

    async fn recover(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError>;

    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateAccount,
    ) -> Result<AccountUpdateResult, AdminError>;

    async fn batch_update(
        &self,
        context: &MutationContext,
        command: BatchUpdateAccounts,
    ) -> Result<AccountsUpdateResult, AdminError>;

    async fn account_configuration(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<Option<crate::model::provider_credentials::ProviderDocument>, AdminError> {
        Ok(None)
    }

    async fn quota(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<AccountDirectoryItem, AdminError>;

    async fn key_budget_references(
        &self,
        account_id: &ProviderAccountId,
        key_groups: &[AccountGroupRef],
    ) -> Result<Vec<ClientKeyBudgetReference>, AdminError>;

    async fn quota_forecast(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountQuotaForecastReport, AdminError>;

    async fn personal_info(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<AccountPersonalInfo, AdminError> {
        Err(AdminError::invalid("该服务商不支持个人信息查询"))
    }

    async fn profile_avatar(
        &self,
        _account_id: &ProviderAccountId,
    ) -> Result<ProviderProfileAvatar, AdminError> {
        Err(AdminError::invalid("该服务商不支持账号头像"))
    }

    async fn reset_credit_automation_status(
        &self,
        _account_id: ProviderAccountId,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        Err(AdminError::invalid("账号不支持自动重置卡"))
    }
    async fn set_reset_credit_automation(
        &self,
        _context: &MutationContext,
        _account_id: ProviderAccountId,
        _enabled: bool,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        Err(AdminError::invalid("账号不支持自动重置卡"))
    }
    async fn reconcile_reset_credit_automation(
        &self,
        _account_id: ProviderAccountId,
    ) -> Result<(), AdminError> {
        Err(AdminError::invalid("账号不支持自动重置卡"))
    }

    async fn reset_credits(
        &self,
        _context: &MutationContext,
        _account_id: ProviderAccountId,
    ) -> Result<ProviderResetCredits, AdminError> {
        Err(AdminError::invalid("该服务商不支持额度重置"))
    }

    async fn consume_reset_credit(
        &self,
        _context: &MutationContext,
        _command: ConsumeProviderResetCredit,
    ) -> Result<ProviderResetCreditResult, AdminError> {
        Err(AdminError::invalid("该服务商不支持额度重置"))
    }

    async fn models(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<ProviderModels, AdminError>;

    async fn model_catalog_document(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderModelCatalogDocument, AdminError>;

    /// 仅受保护管理端可调用，不更改账号启停或客户路由
    async fn diagnose(
        &self,
        _account_id: ProviderAccountId,
        _upstream_model: UpstreamModelId,
        _body: serde_json::Map<String, serde_json::Value>,
    ) -> Result<gateway_core::engine::probe::AccountProbeResult, AdminError> {
        Err(AdminError::invalid("账号诊断接口不可用"))
    }

    async fn test_connection(
        &self,
        target: AccountProbeTarget,
        upstream_model: UpstreamModelId,
    ) -> Result<AccountConnectionTestEventStream, AdminError>;
}

pub(crate) struct DefaultAccountsService {
    accounts: Arc<dyn AccountStore>,
    account_runtime: Arc<dyn AccountRuntimeStore>,
    settings: Arc<dyn crate::ports::store::SettingsStore>,
    timezone: gateway_core::time::DeploymentTimeZone,
    providers: ProviderAdminRegistry,
    published: gateway_core::runtime::RuntimeSnapshotHandle,
    snapshot: Arc<dyn SnapshotControl>,
    probe: Arc<dyn AccountProbe>,
    upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    reset_credit_locks:
        Arc<futures::lock::Mutex<BTreeMap<ProviderAccountId, Arc<futures::lock::Mutex<()>>>>>,
}

impl DefaultAccountsService {
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "账号存储、发布、探测与互联分别通过独立端口注入"
    )]
    pub(crate) fn new(
        accounts: Arc<dyn AccountStore>,
        account_runtime: Arc<dyn AccountRuntimeStore>,
        settings: Arc<dyn crate::ports::store::SettingsStore>,
        timezone: gateway_core::time::DeploymentTimeZone,
        providers: ProviderAdminRegistry,
        published: gateway_core::runtime::RuntimeSnapshotHandle,
        snapshot: Arc<dyn SnapshotControl>,
        probe: Arc<dyn AccountProbe>,
        upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    ) -> Self {
        Self {
            accounts,
            account_runtime,
            settings,
            timezone,
            providers,
            published,
            snapshot,
            probe,
            upstream_info,
            reset_credit_locks: Arc::new(futures::lock::Mutex::new(BTreeMap::new())),
        }
    }

    async fn reset_credit_lock(
        &self,
        account_id: &ProviderAccountId,
    ) -> Arc<futures::lock::Mutex<()>> {
        let mut locks = self.reset_credit_locks.lock().await;
        Arc::clone(
            locks
                .entry(account_id.clone())
                .or_insert_with(|| Arc::new(futures::lock::Mutex::new(()))),
        )
    }

    async fn directory_capacity(&self, ids: &[String]) -> Option<BTreeMap<String, u64>> {
        // 只读取当前页的租约占用；观测失败不能把账号误报为空闲或拖垮目录
        if ids.is_empty() {
            None
        } else {
            match self.account_runtime.account_runtime(ids).await {
                Ok(runtime) => runtime.in_flight,
                Err(error) => {
                    tracing::warn!(error = %error, "account capacity projection is unavailable");
                    None
                }
            }
        }
    }

    async fn directory_page(&self, query: AccountListQuery) -> Result<AccountPage, AdminError> {
        let providers = &self.providers;
        let runtime = self
            .account_runtime
            .active_rate_limits()
            .await
            .map_err(|error| map_store_error(error, "account runtime"))?;
        self.accounts
            .list_accounts(
                query,
                AccountListContext {
                    runtime,
                    plan_sort: Some(providers),
                },
            )
            .await
            .map_err(|error| map_store_error(error, "account directory"))
    }

    async fn read_quotas(
        &self,
        items: &[AccountPageItem],
        rolling_usage: &BTreeMap<String, AccountUsage>,
    ) -> Vec<ProviderQuota> {
        let providers = &self.providers;
        let mut groups = BTreeMap::<_, Vec<usize>>::new();
        for (index, item) in items.iter().enumerate() {
            groups
                .entry(&item.account.provider_kind)
                .or_default()
                .push(index);
        }
        let batches = groups.into_iter().map(|(kind, indices)| async move {
            let provider = match providers.require(kind) {
                Ok(provider) => provider,
                Err(error) => {
                    tracing::warn!(
                        provider = %kind,
                        error = %error,
                        "account directory provider is not registered; showing empty quota"
                    );
                    return Vec::new();
                }
            };
            let requests = indices
                .iter()
                .map(|&index| {
                    let account = &items[index].account;
                    ProviderQuotaReadRequest {
                        account,
                        rolling_usage: rolling_usage.get(&account.id),
                    }
                })
                .collect::<Vec<_>>();
            let results = super::peer_link::upstream::read_quotas(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                &requests,
            )
            .await;
            if results.len() != indices.len() {
                tracing::warn!(
                    provider = %kind,
                    expected = indices.len(),
                    actual = results.len(),
                    "account directory quota batch has invalid length; showing empty quota"
                );
                return Vec::new();
            }
            indices
                .into_iter()
                .zip(results)
                .map(|(index, result)| {
                    let quota = result.unwrap_or_else(|error| {
                        tracing::warn!(
                            account_id = %items[index].account.id,
                            error = %error,
                            "account directory quota projection failed; showing empty quota"
                        );
                        empty_quota()
                    });
                    (index, quota)
                })
                .collect::<Vec<_>>()
        });
        // Provider 可独立完成，回填原页顺序并保留未注册或失败账号的位置
        let mut quotas = vec![empty_quota(); items.len()];
        for (index, quota) in futures::future::join_all(batches)
            .await
            .into_iter()
            .flatten()
        {
            quotas[index] = quota;
        }
        quotas
    }

    async fn load_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountPageItem, AdminError> {
        let runtime = self
            .account_runtime
            .account_runtime(&[account_id.as_str().to_owned()])
            .await
            .map_err(|error| map_store_error(error, "account runtime"))?;
        self.accounts
            .load_account(account_id.as_str(), runtime)
            .await
            .map_err(|error| map_store_error(error, "provider account"))?
            .ok_or_else(|| AdminError::not_found("服务商账号不存在"))
    }

    async fn provider_for_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<(AccountPageItem, Arc<dyn ProviderAdmin>), AdminError> {
        let item = self.load_account(account_id).await?;
        let provider = self
            .providers
            .require(&item.account.provider_kind)
            .map_err(|error| map_provider_error(error, "provider account"))?;
        Ok((item, provider))
    }

    async fn attach_quota_local_usage(
        &self,
        accounts: &[AccountPageItem],
        quotas: &mut [ProviderQuota],
    ) -> Result<(), AdminError> {
        let windows = accounts
            .iter()
            .zip(quotas.iter())
            .flat_map(|(item, quota)| {
                quota
                    .windows
                    .iter()
                    .filter(|window| window.local_usage.is_none())
                    .filter_map(|window| quota_usage_window(&item.account.id, window))
            })
            .collect::<Vec<_>>();
        if windows.is_empty() {
            return Ok(());
        }
        let usage_by_window = self
            .accounts
            .load_account_usage_by_windows(&windows)
            .await
            .map_err(|error| map_store_error(error, "quota window usage"))?
            .into_iter()
            .map(|result| ((result.account_id, result.key), result.usage))
            .collect::<BTreeMap<_, _>>();
        for (item, quota) in accounts.iter().zip(quotas) {
            for window in &mut quota.windows {
                if window.local_usage.is_none()
                    && window.local_usage_attribution != QuotaLocalUsageAttribution::Unavailable
                {
                    window.local_usage = usage_by_window
                        .get(&(item.account.id.clone(), window.key.clone()))
                        .cloned();
                }
            }
        }
        Ok(())
    }

    async fn load_api_key_usage(
        &self,
        accounts: &[AccountPageItem],
        quotas: &[ProviderQuota],
    ) -> Result<BTreeMap<String, SelectedUsage>, AdminError> {
        let now = Utc::now();
        let mut usage = BTreeMap::new();
        // 互联账号复用上游最长 Key 窗口，普通 API Key 从账号创建时累计
        let windows = accounts
            .iter()
            .zip(quotas)
            .filter(|(item, _)| item.account.authentication_kind == "api_key")
            .filter_map(|(item, quota)| {
                if quota
                    .upstream
                    .as_ref()
                    .is_some_and(|upstream| upstream.discovered)
                {
                    usage.insert(item.account.id.clone(), quota.upstream_usage());
                    return None;
                }
                usage.insert(item.account.id.clone(), (None, AccountUsagePeriod::General));
                Some(AccountUsageWindowQuery {
                    models: None,
                    account_id: item.account.id.clone(),
                    key: "account-lifetime".to_owned(),
                    range: TimeRange {
                        start: item.account.created_at,
                        end: now,
                    },
                })
            })
            .collect::<Vec<_>>();
        if windows.is_empty() {
            return Ok(usage);
        }
        for result in self
            .accounts
            .load_account_usage_by_windows(&windows)
            .await
            .map_err(|error| map_store_error(error, "API Key account usage"))?
        {
            if let Some((value, _)) = usage.get_mut(&result.account_id) {
                *value = Some(result.usage);
            }
        }
        Ok(usage)
    }

    async fn publish_and_reload_account(
        &self,
        provider: &dyn ProviderAdmin,
        account_id: &ProviderAccountId,
        config_revision: Revision,
    ) -> Result<AccountRefreshResult, AdminError> {
        publish_account_changes(
            self.upstream_info.as_deref(),
            provider,
            self.snapshot.as_ref(),
            config_revision,
            AccountFactsChange::updated(std::slice::from_ref(account_id)),
        )
        .await?;
        Ok(AccountRefreshResult {
            config_revision,
            account: self.load_directory_item(account_id, false).await?,
        })
    }

    async fn load_directory_item(
        &self,
        account_id: &ProviderAccountId,
        refresh_quota: bool,
    ) -> Result<AccountDirectoryItem, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        let account = &stored.account;
        if refresh_quota
            && !account_capabilities(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                account_id,
                account,
            )
            .quota_refresh
        {
            return Err(AdminError::invalid("该账号不支持刷新额度"));
        }
        let now = Utc::now();
        let lookback = provider.account_usage_lookback();
        let rolling_range = lookback
            .range(now, self.timezone)
            .map_err(|_| AdminError::internal("时间超出支持范围"))?;
        let ids = vec![account.id.clone()];
        let rolling_usage = self
            .accounts
            .load_account_usage(rolling_range, &ids)
            .await
            .map_err(|error| map_store_error(error, "rolling account usage"))?;
        let rolling_usage = rolling_usage.into_iter().next();
        let mut quota = match super::peer_link::upstream::read_quota(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            account,
            ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh: refresh_quota,
                rolling_usage: rolling_usage.clone(),
            },
        )
        .await
        {
            Ok(quota) => quota,
            // 凭据更新后的账号投影不要求 Provider 提供额度；显式刷新仍须支持该操作
            Err(error)
                if !refresh_quota
                    && error.kind()
                        == crate::ports::provider::ProviderAdminErrorKind::Unsupported =>
            {
                empty_quota()
            }
            Err(error) => return Err(map_provider_error(error, "provider quota")),
        };
        let stored = if refresh_quota {
            self.load_account(account_id).await?
        } else {
            stored
        };
        self.attach_quota_local_usage(
            std::slice::from_ref(&stored),
            std::slice::from_mut(&mut quota),
        )
        .await?;
        let api_key_usage = self
            .load_api_key_usage(std::slice::from_ref(&stored), std::slice::from_ref(&quota))
            .await?
            .remove(&stored.account.id);
        let usage = resolve_account_usage(&quota, rolling_usage, api_key_usage, lookback);
        let schedule_duty = self
            .published
            .snapshot_for_diagnostics()
            .and_then(|snapshot| {
                snapshot.account_schedule_duty(
                    account_id,
                    std::time::SystemTime::now(),
                    quota.shift_usage,
                )
            });
        Ok(self.directory_item(
            account_id,
            stored,
            Some(provider.as_ref()),
            quota,
            usage,
            schedule_duty,
        ))
    }

    fn directory_item(
        &self,
        account_id: &ProviderAccountId,
        mut stored: AccountPageItem,
        provider: Option<&dyn ProviderAdmin>,
        quota: ProviderQuota,
        (usage, usage_period): SelectedUsage,
        schedule_duty: Option<ScheduleDuty>,
    ) -> AccountDirectoryItem {
        let (capabilities, daybreak) = provider
            .map(|provider| {
                (
                    account_capabilities(
                        self.upstream_info.as_deref(),
                        provider,
                        account_id,
                        &stored.account,
                    ),
                    provider.cached_daybreak_tiers(&stored.account),
                )
            })
            .unwrap_or_default();
        AccountDirectoryItem {
            capabilities,
            daybreak,
            schedule_duty,
            model_cooldowns: stored.model_cooldowns,
            platform_icon: stored.platform_icon,
            outbound_proxy_summary: stored.outbound_proxy_summary,
            protection_rules: stored.protection_rules,
            capacity: super::peer_link::upstream::account_capacity(
                &stored.account,
                stored.capacity,
                &quota,
            ),
            plan_type_display: self.providers.resolve_account_plan(
                stored.account.provider_kind.as_str(),
                &mut stored.account.plan_type,
                Some(&quota),
            ),
            projection: stored.projection,
            usage,
            usage_period,
            account: stored.account,
            quota,
        }
    }
}

#[async_trait]
impl AccountsService for DefaultAccountsService {
    async fn egress_accounts(
        &self,
        query: EgressAccountsQuery,
    ) -> Result<EgressAccountsPage, AdminError> {
        super::egress::list(self.accounts.as_ref(), query).await
    }

    async fn commit_egress(
        &self,
        input: EgressCommitInput,
        context: &MutationContext,
    ) -> Result<EgressReceipt, AdminError> {
        super::egress::commit(
            self.accounts.as_ref(),
            self.snapshot.as_ref(),
            input,
            context,
        )
        .await
    }

    async fn egress_receipt(&self, key: &str) -> Result<EgressReceipt, AdminError> {
        super::egress::receipt(self.accounts.as_ref(), key).await
    }

    async fn egress_settings(&self) -> Result<EgressSettings, AdminError> {
        super::egress::settings(self.accounts.as_ref()).await
    }

    async fn update_egress_settings(
        &self,
        command: UpdateEgressSettings,
        context: &MutationContext,
    ) -> Result<EgressSettings, AdminError> {
        super::egress::update_settings(
            self.accounts.as_ref(),
            self.snapshot.as_ref(),
            command,
            context,
        )
        .await
    }

    async fn move_native_refresh_group_member(
        &self,
        context: &MutationContext,
        command: NativeRefreshGroupMove,
    ) -> Result<bool, AdminError> {
        let candidates = self
            .accounts
            .native_refresh_group_candidates(&command)
            .await
            .map_err(|error| map_store_error(error, "native refresh observations"))?;
        if candidates.is_empty() {
            return Ok(false);
        }
        let ids = candidates
            .iter()
            .map(|candidate| candidate.account_id.clone())
            .collect::<Vec<_>>();
        let runtime = self
            .account_runtime
            .account_runtime(&ids)
            .await
            .map_err(|error| map_store_error(error, "account runtime"))?;
        let Some(in_flight) = runtime.in_flight else {
            return Ok(false);
        };
        let Some(candidate) = candidates
            .iter()
            .find(|candidate| in_flight.get(&candidate.account_id).copied().unwrap_or(0) == 0)
        else {
            return Ok(false);
        };
        let provider = self
            .providers
            .require(&command.provider)
            .map_err(|error| map_provider_error(error, "provider account"))?;
        let account_id = ProviderAccountId::new(candidate.account_id.clone())
            .map_err(|_| AdminError::internal("原生刷新归组账号 ID 不合法"))?;
        let Some(revision) = self
            .accounts
            .move_native_refresh_group_member(&command, candidate, context)
            .await
            .map_err(|error| map_store_error(error, "native refresh group update"))?
        else {
            return Ok(false);
        };
        super::notify_account_facts_changed(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            AccountFactsChange::updated(std::slice::from_ref(&account_id)),
        )
        .await;
        publish_committed(self.snapshot.as_ref(), revision).await?;
        Ok(true)
    }

    async fn concurrency(
        &self,
        account_id: ProviderAccountId,
        page: u32,
        page_size: u32,
    ) -> Result<crate::model::accounts::AccountConcurrencyPage, AdminError> {
        let offset = page
            .checked_sub(1)
            .and_then(|page| page.checked_mul(page_size))
            .filter(|_| (1..=100).contains(&page_size))
            .ok_or_else(|| AdminError::invalid("并发明细分页参数无效"))?;
        if !self
            .accounts
            .account_exists(account_id.as_str())
            .await
            .map_err(|error| map_store_error(error, "account concurrency"))?
        {
            return Err(AdminError::not_found("账号不存在"));
        }
        self.account_runtime
            .account_concurrency(account_id.as_str(), u64::from(offset), page_size)
            .await
            .map_err(|error| map_store_error(error, "account concurrency"))
    }

    async fn status_page(
        &self,
        query: AccountListQuery,
    ) -> Result<(AccountPage, Vec<ProviderQuota>), AdminError> {
        let page = self.directory_page(query).await?;
        let quotas = self.read_quotas(&page.items, &BTreeMap::new()).await;
        Ok((page, quotas))
    }

    async fn overload_expiries(
        &self,
    ) -> Result<BTreeMap<String, chrono::DateTime<Utc>>, AdminError> {
        self.accounts
            .overload_expiries()
            .await
            .map_err(|error| map_store_error(error, "account overloads"))
    }

    async fn reauth_page(
        &self,
        query: AccountListQuery,
    ) -> Result<(AccountPage, BTreeMap<String, chrono::DateTime<Utc>>), AdminError> {
        let (mut page, quotas) = self.status_page(query).await?;
        let now = Utc::now();
        let mut windows = Vec::with_capacity(page.items.len());
        let mut errors = Vec::new();
        for (item, quota) in page.items.iter_mut().zip(quotas) {
            let account = &mut item.account;
            let _ = self.providers.resolve_account_plan(
                account.provider_kind.as_str(),
                &mut account.plan_type,
                Some(&quota),
            );
            if account.authentication_kind != "oauth" {
                continue;
            }
            if item.projection.status.as_str() == "error" {
                errors.push(account.id.clone());
            }
            let selected = quota
                .usage_windows()
                .min_by_key(|(_, period)| *period)
                .and_then(|(window, _)| quota_usage_window(&account.id, window));
            if let Some(window) = selected {
                windows.push(window);
            } else {
                let lookback = self
                    .providers
                    .require(&account.provider_kind)
                    .map(|provider| provider.account_usage_lookback())
                    .unwrap_or_default();
                windows.push(AccountUsageWindowQuery {
                    account_id: account.id.clone(),
                    models: None,
                    key: "lookback".to_owned(),
                    range: lookback
                        .range(now, self.timezone)
                        .map_err(|_| AdminError::internal("时间超出支持范围"))?,
                });
            }
        }
        let (last_used, in_flight) = futures::join!(
            self.accounts.account_last_used(&windows),
            self.directory_capacity(&errors)
        );
        for item in &mut page.items {
            if item.projection.status.as_str() == "error" {
                item.capacity.used_slots = in_flight
                    .as_ref()
                    .map(|counts| counts.get(&item.account.id).copied().unwrap_or(0));
            }
        }
        Ok((
            page,
            last_used.map_err(|error| map_store_error(error, "account latest usage"))?,
        ))
    }

    async fn list(&self, query: AccountListQuery) -> Result<AccountDirectoryPage, AdminError> {
        let providers = &self.providers;
        let page = self.directory_page(query).await?;
        let now = Utc::now();
        let ids = page
            .items
            .iter()
            .map(|item| item.account.id.clone())
            .collect::<Vec<_>>();
        let in_flight = self.directory_capacity(&ids).await;
        let mut usage_groups = BTreeMap::<AccountUsageLookback, Vec<String>>::new();
        for item in &page.items {
            let lookback = providers
                .require(&item.account.provider_kind)
                .map(|provider| provider.account_usage_lookback())
                .unwrap_or_default();
            usage_groups
                .entry(lookback)
                .or_default()
                .push(item.account.id.clone());
        }
        let mut rolling_usage = BTreeMap::new();
        for (lookback, ids) in usage_groups {
            let range = lookback
                .range(now, self.timezone)
                .map_err(|_| AdminError::internal("时间超出支持范围"))?;
            let usages = self
                .accounts
                .load_account_usage(range, &ids)
                .await
                .map_err(|error| map_store_error(error, "local account usage"))?;
            rolling_usage.extend(
                usages
                    .into_iter()
                    .map(|usage| (usage.account_id.clone(), usage)),
            );
        }
        let mut quotas = self.read_quotas(&page.items, &rolling_usage).await;
        self.attach_quota_local_usage(&page.items, &mut quotas)
            .await?;
        let mut api_key_usage = self.load_api_key_usage(&page.items, &quotas).await?;
        let published = self.published.snapshot_for_diagnostics();
        let mut items = Vec::with_capacity(page.items.len());
        for (mut item, quota) in page.items.into_iter().zip(quotas) {
            let id = ProviderAccountId::new(item.account.id.clone())
                .map_err(|_| AdminError::invalid("服务商账号 ID 不合法"))?;
            let provider = providers.require(&item.account.provider_kind).ok();
            let lookback = provider
                .as_deref()
                .map(ProviderAdmin::account_usage_lookback)
                .unwrap_or_default();
            let usage = resolve_account_usage(
                &quota,
                rolling_usage.remove(&item.account.id),
                api_key_usage.remove(&item.account.id),
                lookback,
            );
            let schedule_duty = published.as_ref().and_then(|snapshot| {
                snapshot.account_schedule_duty(&id, now.into(), quota.shift_usage)
            });
            item.capacity.used_slots = in_flight
                .as_ref()
                .map(|counts| counts.get(&item.account.id).copied().unwrap_or(0));
            items.push(self.directory_item(
                &id,
                item,
                provider.as_deref(),
                quota,
                usage,
                schedule_duty,
            ));
        }
        Ok(AccountDirectoryPage {
            config_revision: page.config_revision,
            items,
            total: page.total,
            summary: page.summary,
        })
    }

    async fn export(
        &self,
        context: &MutationContext,
        account_ids: Vec<ProviderAccountId>,
    ) -> Result<AccountExportBundle, AdminError> {
        if account_ids.is_empty() || account_ids.len() > 200 {
            return Err(AdminError::invalid("账号导出数量必须在 1 到 200 之间"));
        }
        if account_ids.iter().collect::<BTreeSet<_>>().len() != account_ids.len() {
            return Err(AdminError::invalid("账号导出列表包含重复 ID"));
        }
        let mut scopes = self
            .accounts
            .credential_export_scopes(&account_ids)
            .await
            .map_err(|error| map_store_error(error, "provider account export"))?;
        let mut grouped = BTreeMap::new();
        // 混选时先检查每个账号的导出能力，再读取任何一组明文凭据
        for id in &account_ids {
            let scope = scopes
                .remove(id.as_str())
                .ok_or_else(|| AdminError::not_found("服务商账号不存在"))?;
            let provider = self
                .providers
                .require(&scope.provider_kind)
                .map_err(|error| map_provider_error(error, "provider account"))?;
            if !provider
                .account_capabilities(id, &scope.authentication_kind)
                .credential_export
            {
                return Err(AdminError::invalid("所选账号不支持导出"));
            }
            let (_, accounts) = grouped
                .entry(scope.provider_kind)
                .or_insert_with(|| (provider, Vec::new()));
            accounts.push((id.clone(), scope.authentication_kind));
        }
        let mut documents = Vec::with_capacity(grouped.len());
        for (provider_kind, (provider, accounts)) in grouped {
            let credentials = self
                .accounts
                .load_credentials_for_export(&provider_kind, &accounts)
                .await
                .map_err(|error| map_store_error(error, "provider account export"))?;
            documents.push(
                provider
                    .export_credentials(credentials)
                    .await
                    .map_err(|error| map_provider_error(error, "provider account export"))?,
            );
        }
        self.accounts
            .record_credential_export(&account_ids, context)
            .await
            .map_err(|error| map_store_error(error, "provider account export audit"))?;
        Ok(AccountExportBundle {
            exported_at: Utc::now(),
            documents,
        })
    }

    async fn refresh(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError> {
        let (stored, provider) = self.provider_for_account(&account_id).await?;
        let account = stored.account;
        let prepared = provider
            .prepare_refresh(PrepareCredentialRefresh {
                account: account.clone(),
            })
            .await
            .map_err(|error| map_provider_error(error, "provider credential refresh"))?;
        validate_prepared_rotation(&account, &prepared, "provider credential refresh")?;
        let result = commit_credential_refresh(
            self.accounts.as_ref(),
            prepared,
            context,
            "provider credential refresh",
        )
        .await?;
        self.publish_and_reload_account(
            provider.as_ref(),
            &result.account_id,
            result.config_revision,
        )
        .await
    }

    async fn recover(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<AccountRefreshResult, AdminError> {
        let (stored, provider) = self.provider_for_account(&account_id).await?;
        let config_revision = if stored.account.enabled {
            self.accounts
                .recover_account(&account_id, context)
                .await
                .map_err(|error| map_store_error(error, "provider account recovery"))?
                .config_revision
        } else {
            // 停用只表示不参与调度，重新启用不能抹除已观测的额度、凭据或冷却事实
            self.accounts
                .batch_update_accounts(
                    BatchUpdateAccounts {
                        quota_settings: None,
                        auto_use_quota_credits: None,
                        scheduling_ends_at: None,
                        expected_scheduling_ends_at: None,
                        account_ids: vec![account_id.to_string()],
                        enabled: Some(true),
                        concurrency_limit: None,
                        weight: None,
                        model_access: None,
                        group_ids: None,
                        outbound_proxy: None,
                    },
                    Default::default(),
                    context,
                )
                .await
                .map_err(|error| map_store_error(error, "enable provider account"))?
                .config_revision
        };
        self.publish_and_reload_account(provider.as_ref(), &account_id, config_revision)
            .await
    }

    async fn update(
        &self,
        context: &MutationContext,
        command: UpdateAccount,
    ) -> Result<AccountUpdateResult, AdminError> {
        let account_id = ProviderAccountId::new(command.account_id.clone())
            .map_err(|_| AdminError::invalid("服务商账号 ID 不合法"))?;
        let (_, provider) = self.provider_for_account(&account_id).await?;
        let enabled = command.enabled;
        let result = self
            .accounts
            .update_account(command, context)
            .await
            .map_err(|error| map_store_error(error, "provider account"))?;
        if !enabled {
            super::notify_account_unavailable(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                &account_id,
            )
            .await;
        }
        publish_account_changes(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            self.snapshot.as_ref(),
            result.config_revision,
            AccountFactsChange::updated(std::slice::from_ref(&account_id)),
        )
        .await?;
        Ok(result)
    }

    async fn batch_update(
        &self,
        context: &MutationContext,
        command: BatchUpdateAccounts,
    ) -> Result<AccountsUpdateResult, AdminError> {
        let account_ids = command
            .account_ids
            .iter()
            .map(|id| {
                ProviderAccountId::new(id.clone())
                    .map_err(|_| AdminError::invalid("服务商账号 ID 不合法"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut providers = BTreeMap::<
            ProviderKind,
            (
                Arc<dyn ProviderAdmin>,
                Vec<ProviderAccountId>,
                Vec<ProviderAccountId>,
            ),
        >::new();
        let mut pauses = BTreeMap::new();
        for account_id in &account_ids {
            let (mut item, provider) = self.provider_for_account(account_id).await?;
            if let Some(settings) = &command.quota_settings {
                if !provider
                    .account_capabilities(account_id, &item.account.authentication_kind)
                    .quota_settings_supported
                {
                    return Err(AdminError::invalid("该账号不支持额度桶设置"));
                }
                let previous_settings = item.account.quota_settings.clone();
                let settings = settings.clone();
                let mut observed_at = None;
                let mut paused = false;
                if !settings.is_empty() {
                    item.account.quota_settings = settings.clone();
                    let quota = provider
                        .read_quotas(&[ProviderQuotaReadRequest {
                            account: &item.account,
                            rolling_usage: None,
                        }])
                        .await
                        .into_iter()
                        .next()
                        .ok_or_else(|| AdminError::invalid("缺少账号额度观测结果"))?
                        .map_err(|error| map_provider_error(error, "provider quota"))?;
                    for key in settings.keys() {
                        let window = quota.windows.iter().find(|window| window.key == key);
                        if window.is_none() && !previous_settings.contains(key) {
                            return Err(AdminError::invalid("只能设置已观测的额度桶"));
                        }
                        if window.is_some_and(|window| {
                            window.local_usage_attribution
                                != QuotaLocalUsageAttribution::AccountWide
                        }) {
                            return Err(AdminError::invalid("只能设置通用额度桶"));
                        }
                    }
                    observed_at = quota.observed_at;
                    paused = !quota.paused_windows.is_empty();
                }
                pauses.insert(
                    item.account.id.clone(),
                    crate::model::accounts::PreparedQuotaPause {
                        settings,
                        previous_settings,
                        revision: item.account.credential_revision,
                        observed_at,
                        paused,
                    },
                );
            }
            if command.auto_use_quota_credits.is_some()
                && !provider
                    .account_capabilities(account_id, &item.account.authentication_kind)
                    .quota_credits
            {
                return Err(AdminError::invalid("该账号不支持使用额度点数"));
            }
            let (_, selected, exhausted) = providers
                .entry(item.account.provider_kind)
                .or_insert_with(|| (provider, Vec::new(), Vec::new()));
            selected.push(account_id.clone());
            if command.auto_use_quota_credits == Some(true)
                && !item.account.auto_use_quota_credits
                && item.account.quota.is_exhausted()
            {
                exhausted.push(account_id.clone());
            }
        }
        let enabled = command.enabled;
        let result = self
            .accounts
            .batch_update_accounts(command, pauses, context)
            .await
            .map_err(|error| map_store_error(error, "provider accounts"))?;
        for (provider, provider_ids, _) in providers.values() {
            if enabled == Some(false) {
                for account_id in provider_ids {
                    super::notify_account_unavailable(
                        self.upstream_info.as_deref(),
                        provider.as_ref(),
                        account_id,
                    )
                    .await;
                }
            }
            super::notify_account_facts_changed(
                self.upstream_info.as_deref(),
                provider.as_ref(),
                AccountFactsChange::updated(provider_ids),
            )
            .await;
        }
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        for (provider, _, exhausted) in providers.into_values() {
            if exhausted.is_empty() {
                continue;
            }
            super::credential_mutation::observe_account_quotas(
                self.upstream_info.as_ref(),
                &provider,
                &self.accounts,
                AccountFactsChange::updated(&exhausted),
                context.request_id.as_str(),
            );
        }
        Ok(result)
    }

    async fn account_configuration(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<Option<crate::model::provider_credentials::ProviderDocument>, AdminError> {
        let (_, provider) = self.provider_for_account(account_id).await?;
        provider
            .account_configuration(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider account configuration"))
    }

    async fn quota(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<AccountDirectoryItem, AdminError> {
        self.load_directory_item(account_id, refresh).await
    }

    async fn key_budget_references(
        &self,
        account_id: &ProviderAccountId,
        key_groups: &[AccountGroupRef],
    ) -> Result<Vec<ClientKeyBudgetReference>, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        if !key_groups.is_empty()
            && !stored.account.groups.iter().any(|account_group| {
                account_group.enabled && key_groups.iter().any(|group| group.id == account_group.id)
            })
        {
            return Err(AdminError::bad_request("参考账号不在此密钥的账号范围内"));
        }
        // 只取已观测的额度边界，预览与确认都不触发上游刷新或账号用量聚合
        let quota = match super::peer_link::upstream::read_quota(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            &stored.account,
            ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh: false,
                rolling_usage: None,
            },
        )
        .await
        {
            Ok(quota) => quota,
            Err(error)
                if error.kind() == crate::ports::provider::ProviderAdminErrorKind::Unsupported =>
            {
                return Ok(Vec::new());
            }
            Err(error) => return Err(map_provider_error(error, "provider quota")),
        };
        let now = Utc::now();
        Ok(quota
            .windows
            .into_iter()
            .filter_map(|window| ClientKeyBudgetReference::from_current_window(window, now))
            .collect())
    }

    async fn quota_forecast(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountQuotaForecastReport, AdminError> {
        let (stored, provider) = self.provider_for_account(account_id).await?;
        if !provider
            .account_capabilities(account_id, &stored.account.authentication_kind)
            .quota_forecast
        {
            return Err(AdminError::invalid("该账号不支持额度预测"));
        }
        let quota = super::peer_link::upstream::read_quota(
            self.upstream_info.as_deref(),
            provider.as_ref(),
            &stored.account,
            ProviderQuotaRequest {
                account_id: account_id.clone(),
                refresh: false,
                rolling_usage: None,
            },
        )
        .await
        .map_err(|error| map_provider_error(error, "forecast quota snapshot"))?;
        let now = Utc::now();
        let mut samples = Vec::new();
        let mut selected_keys = BTreeSet::new();
        for period in [AccountUsagePeriod::Weekly, AccountUsagePeriod::Monthly] {
            let Some((window, _)) = quota_forecast_source_window(&quota, period) else {
                continue;
            };
            // 缺少一个周期时两个结果会复用同一窗口，只查询一次历史快照
            if !selected_keys.insert(window.key.as_str()) {
                continue;
            }
            let (Some(mut query), Some(observed), Some(percent)) = (
                quota_usage_window(account_id.as_str(), window),
                quota.observed_at,
                window.used_percent,
            ) else {
                continue;
            };
            let reset_at = query.range.end;
            let window_duration = reset_at - query.range.start;
            query.range.start = query.range.start.max(stored.account.created_at);
            if query.range.start >= observed
                || observed > now
                || now >= query.range.end
                || !percent.is_finite()
                || !(0.0..=100.0).contains(&percent)
            {
                continue;
            }
            query.range.end = observed;
            let history = self
                .accounts
                .load_quota_forecast_history(&query)
                .await
                .map_err(|error| map_store_error(error, "forecast paired usage"))?;
            let mut points = Vec::new();
            let mut plan_changed = false;
            for point in history.points {
                let Some(fact) =
                    provider.quota_forecast_observation(&point.provider_observation, window)
                else {
                    continue;
                };
                let (Some(current_plan), Some(previous_plan)) =
                    (quota.plan_type.as_deref(), fact.plan_type.as_deref())
                else {
                    continue;
                };
                let Some(start) = fact.reset_at.checked_sub_signed(window_duration) else {
                    continue;
                };
                if point.completed_at >= observed
                    || point.started_at < query.range.start
                    || point.completed_at < start
                    || point.completed_at >= fact.reset_at
                {
                    continue;
                }
                if !current_plan.eq_ignore_ascii_case(previous_plan) {
                    points.clear();
                    plan_changed = true;
                    continue;
                }
                points.push(QuotaForecastPoint {
                    started_at: point.started_at,
                    observed_at: point.completed_at,
                    reset_at: fact.reset_at,
                    used_percent: fact.used_percent,
                    usage: point.usage,
                });
            }
            let sample = select_forecast_sample(
                window.key.clone(),
                query.range.start,
                QuotaForecastPoint {
                    started_at: observed,
                    observed_at: observed,
                    reset_at,
                    used_percent: percent,
                    usage: history.usage,
                },
                points,
                history.pending_request_count,
                plan_changed,
            );
            samples.push(sample);
        }
        Ok(AccountQuotaForecastReport {
            account_id: account_id.to_string(),
            generated_at: now,
            forecasts: account_quota_forecasts(&quota, stored.account.created_at, now, &samples),
        })
    }

    async fn personal_info(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<AccountPersonalInfo, AdminError> {
        let (initial, provider) = self.provider_for_account(account_id).await?;
        // 两项读取相互独立；不因其中一项失败而取消另一项，也不触发凭据或额度刷新
        let (profile, subscription) = futures::join!(
            provider.profile_statistics(account_id),
            provider.subscription(account_id),
        );
        let profile =
            profile.map_err(|error| map_provider_error(error, "provider profile statistics"));
        let subscription = subscription
            .map_err(|error| map_provider_error(error, "provider subscription"))
            .ok()
            .flatten();

        // 汇聚等待期间发生重新授权、换绑或删除时，不返回混合身份的数据
        let current = self.load_account(account_id).await?;
        if current.account.provider_kind != initial.account.provider_kind
            || current.account.credential_revision != initial.account.credential_revision
            || current.account.upstream_user_id != initial.account.upstream_user_id
            || current.account.upstream_account_id != initial.account.upstream_account_id
        {
            return Err(AdminError::conflict("账号身份已变化，请刷新信息后重试"));
        }
        Ok(AccountPersonalInfo {
            profile,
            subscription,
        })
    }

    async fn profile_avatar(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderProfileAvatar, AdminError> {
        let (_, provider) = self.provider_for_account(account_id).await?;
        provider
            .profile_avatar(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider profile avatar"))
    }

    async fn reset_credit_automation_status(
        &self,
        account_id: ProviderAccountId,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        self.automation_status(&account_id).await
    }
    async fn set_reset_credit_automation(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
        enabled: bool,
    ) -> Result<crate::model::reset_credit_automation::ResetCreditAutomationStatus, AdminError>
    {
        self.configure_automation(context, &account_id, enabled)
            .await
    }
    async fn reconcile_reset_credit_automation(
        &self,
        account_id: ProviderAccountId,
    ) -> Result<(), AdminError> {
        self.reconcile_automation(&account_id).await
    }

    async fn reset_credits(
        &self,
        context: &MutationContext,
        account_id: ProviderAccountId,
    ) -> Result<ProviderResetCredits, AdminError> {
        let lock = self.reset_credit_lock(&account_id).await;
        let _guard = lock.lock().await;
        let credits = self
            .reset_credits_upstream(context, account_id.clone())
            .await?;
        if let Err(error) = self.remember_reset_credits(&account_id, &credits).await {
            tracing::warn!(
                account_id = account_id.as_str(),
                error_kind = error.kind().as_str(),
                "保存重置卡计划失败"
            );
        }
        Ok(credits)
    }

    async fn consume_reset_credit(
        &self,
        context: &MutationContext,
        command: ConsumeProviderResetCredit,
    ) -> Result<ProviderResetCreditResult, AdminError> {
        let lock = self.reset_credit_lock(&command.account_id).await;
        let _guard = lock.lock().await;
        let automation = self
            .accounts
            .reset_credit_automation(command.account_id.as_str())
            .await
            .map_err(|e| map_store_error(e, "reset-credit automation"))?;
        if automation.as_ref().is_some_and(|record| {
            record.state.quota_refresh.is_some()
                || record
                    .state
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.credit.expires_at > Utc::now())
        }) {
            return Err(AdminError::new(
                crate::model::AdminErrorKind::Conflict,
                "自动重置结果待确认，请稍后刷新",
            ));
        }
        let account_id = command.account_id.clone();
        let baseline = self.quota_refresh_baseline(&account_id).await;
        let requested_credit = command.credit_id.clone();
        let result = self.consume_reset_credit_upstream(context, command).await?;
        if matches!(result.code.as_str(), "reset" | "already_redeemed") {
            // 停用会保留用卡计划，仍需移除已确认消费的卡片
            if let Err(error) = self
                .forget_redeemed_credit(
                    &account_id,
                    result
                        .credit
                        .as_ref()
                        .map(|credit| credit.id.as_str())
                        .or(requested_credit.as_deref()),
                )
                .await
            {
                tracing::warn!(
                    account_id = account_id.as_str(),
                    error_kind = error.kind().as_str(),
                    "更新已使用的重置卡计划失败"
                );
            }
            self.remember_consumed_quota_refresh(&account_id, baseline, &result.code)
                .await
                .map_err(|_| {
                    AdminError::upstream_result_unknown(
                        "重置卡已返回确认结果，但额度核验任务尚未保存，请核对后沿用原操作编号",
                    )
                })?;
        }
        Ok(result)
    }

    async fn models(
        &self,
        account_id: &ProviderAccountId,
        refresh: bool,
    ) -> Result<ProviderModels, AdminError> {
        let (_, provider) = self.provider_for_account(account_id).await?;
        provider
            .models(account_id, refresh)
            .await
            .map_err(|error| map_provider_error(error, "provider model catalog"))
    }

    async fn model_catalog_document(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderModelCatalogDocument, AdminError> {
        let (_, provider) = self.provider_for_account(account_id).await?;
        provider
            .model_catalog_document(account_id)
            .await
            .map_err(|error| map_provider_error(error, "provider model catalog document"))
    }

    async fn diagnose(
        &self,
        account_id: ProviderAccountId,
        upstream_model: UpstreamModelId,
        mut body: serde_json::Map<String, serde_json::Value>,
    ) -> Result<gateway_core::engine::probe::AccountProbeResult, AdminError> {
        let (stored, _) = self.provider_for_account(&account_id).await?;
        if stored.account.provider_kind.as_str() != "openai" {
            return Err(AdminError::invalid("诊断仅支持 OpenAI 账号"));
        }
        body.insert(
            "model".to_owned(),
            serde_json::Value::String(upstream_model.as_str().to_owned()),
        );
        body.insert("store".to_owned(), serde_json::Value::Bool(false));
        body.insert("stream".to_owned(), serde_json::Value::Bool(true));
        if body.contains_key("previous_response_id") || body.contains_key("tools") {
            return Err(AdminError::invalid("诊断不支持工具或会话续接"));
        }
        let payload = gateway_core::operation::ProtocolPayload::json_object("openai", body)
            .map_err(|_| AdminError::invalid("诊断请求无效"))?;
        let operation = gateway_core::operation::Operation::Generate(
            gateway_core::operation::GenerateRequest::from_protocol_payload(payload),
        );
        self.probe
            .probe(
                AccountProbeRequest {
                    target: AccountProbeTarget::ConnectionTest(account_id),
                    provider_kind: stored.account.provider_kind,
                    upstream_model,
                    operation,
                },
                None,
            )
            .await
            .map_err(|_| AdminError::invalid("账号诊断未能完成，上游请求不自动重放"))
    }

    async fn test_connection(
        &self,
        target: AccountProbeTarget,
        upstream_model: UpstreamModelId,
    ) -> Result<AccountConnectionTestEventStream, AdminError> {
        let (stored, provider) = self.provider_for_account(target.account_id()).await?;
        let account = stored.account;
        let model = upstream_model.as_str().to_owned();
        let operation = provider
            .connection_test_operation(&upstream_model, CONNECTION_TEST_INPUT)
            .await
            .map_err(|error| map_provider_error(error, "provider connection test"))?;
        let initial = vec![
            AccountConnectionTestEvent::Started {
                model: model.clone(),
            },
            AccountConnectionTestEvent::Request {
                model,
                input_text: CONNECTION_TEST_INPUT.to_owned(),
                stream: true,
                store: false,
            },
        ];
        let probe = Arc::clone(&self.probe);
        let terminal = futures::stream::once(async move {
            let result = probe
                .probe(
                    AccountProbeRequest {
                        target,
                        provider_kind: account.provider_kind,
                        upstream_model,
                        operation,
                    },
                    None,
                )
                .await;
            match result {
                Ok(result) => result
                    .text
                    .into_iter()
                    .map(|text| AccountConnectionTestEvent::Content { text })
                    .chain(std::iter::once(AccountConnectionTestEvent::Completed))
                    .collect(),
                Err(error) => {
                    let upstream_status = error
                        .upstream_response()
                        .map(gateway_core::engine::probe::AccountProbeUpstreamResponse::status);
                    let upstream_content_type = error
                        .upstream_response()
                        .and_then(|response| response.content_type())
                        .and_then(|value| std::str::from_utf8(value).ok())
                        .map(ToOwned::to_owned);
                    let upstream_body = error
                        .upstream_response()
                        .and_then(gateway_core::engine::probe::AccountProbeUpstreamResponse::body)
                        .map(|body| String::from_utf8_lossy(body).into_owned());
                    let message = error.client_message().to_owned();
                    vec![AccountConnectionTestEvent::Failed {
                        source: error.source(),
                        gateway_error_code: error.kind(),
                        proxy_hint: error.proxy_hint(),
                        send_state: error.send_state(),
                        message,
                        provider_error_code: error.client_error_code().map(ToOwned::to_owned),
                        provider_error_type: error.client_error_type().map(ToOwned::to_owned),
                        upstream_status,
                        upstream_content_type,
                        upstream_body,
                    }]
                }
            }
        })
        .flat_map(futures::stream::iter);
        Ok(Box::pin(futures::stream::iter(initial).chain(terminal)))
    }
}

fn resolve_account_usage(
    quota: &ProviderQuota,
    rolling_usage: Option<AccountUsage>,
    api_key_usage: Option<SelectedUsage>,
    lookback: AccountUsageLookback,
) -> SelectedUsage {
    if let Some(usage) = api_key_usage {
        return usage;
    }
    if let Some((window, period)) = quota.usage_window() {
        return (window.local_usage.clone(), period);
    }
    // 模型分组额度无法归属整号用量，本地统计独立回退，不能为此合成上游额度桶
    (rolling_usage, lookback.period())
}

fn map_reset_credits_error_after_refresh(
    error: crate::ports::provider::ProviderAdminError,
) -> AdminError {
    if error.kind() == crate::ports::provider::ProviderAdminErrorKind::CredentialRefreshRequired {
        return AdminError::bad_gateway("上游服务拒绝了刷新后的凭据");
    }
    map_provider_error(error, "provider reset credits")
}

/// 账号目录中单个账号 quota 读取失败时使用的空额度投影
fn empty_quota() -> ProviderQuota {
    ProviderQuota::default()
}

fn quota_usage_window(
    account_id: &str,
    window: &ProviderQuotaWindow,
) -> Option<AccountUsageWindowQuery> {
    let models = match &window.local_usage_attribution {
        QuotaLocalUsageAttribution::AccountWide => None,
        QuotaLocalUsageAttribution::Models(ids) => Some(ids.clone()),
        QuotaLocalUsageAttribution::Unavailable => return None,
    };
    let (start, reset_at) = window.observed_bounds()?;
    let range = TimeRange::new(start, reset_at).ok()?;
    // 上游百分比以该 reset 边界定义；以当前时间回推会让本地 Token 属于另一窗口
    Some(AccountUsageWindowQuery {
        models,
        account_id: account_id.to_owned(),
        key: window.key.clone(),
        range,
    })
}
