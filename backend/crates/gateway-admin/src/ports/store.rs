//! 管理控制面所需的持久化能力
//!
//! 端口按业务资源拆分，方法使用领域模型，不暴露连接池、事务或 Redis client

use std::{collections::BTreeMap, net::IpAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_core::account::{OutboundProxy, ProviderAccountId};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::backup::BackupStorePorts;
use crate::model::{
    MutationContext, Revision,
    account_groups::{
        AccountGroupListQuery, AccountGroupMemberFact, AccountGroupMutation,
        AccountGroupOptionsPage, AccountGroupPage, DeleteAccountGroup, NewAccountGroup,
        SetAccountGroupEnabled, UpdateAccountGroup,
    },
    accounts::{
        AccountListQuery, AccountPage, AccountPageItem, AccountRuntimeSnapshot,
        AccountUpdateResult, AccountUsage, AccountUsageWindowQuery, AccountUsageWindowResult,
        AccountsUpdateResult, AntigravityHealthRecheckCandidate, BatchUpdateAccounts,
        DeleteAccounts, NativeRefreshGroupCandidate, NativeRefreshGroupMove, UpdateAccount,
    },
    auth::{AdminAuditEvent, AuthSession},
    client_keys::{
        BatchUpdateClientKeys, BudgetReferenceAccountPage, ClientKeyBudgetMutationOrigin,
        ClientKeyBudgetWindow, ClientKeyBudgetWindowPeriod, ClientKeyListQuery,
        ClientKeyOptionsPage, ClientKeyOptionsQuery, ClientKeyPage, ClientKeyRecord,
        ClientKeySecret, DeleteClientKey, NewClientKey, ResetClientKeyBudget,
        SetClientKeyBudgetWindow, SetClientKeyEnabled, UpdateClientKey,
        UpdateClientKeyBudgetLimits,
    },
    observability::{
        DashboardObservation, DashboardQuery, DiagnosticDimension, DiagnosticsObservation,
        Granularity, OpsErrorPage, OpsErrorQuery, RequestMetricPoint, TimeRange,
        UsageBillingProjection, UsageCalculatedBillingFact, UsageDetail, UsageFilter,
        UsageInsightMetric, UsageInsightsObservation, UsagePage, UsageQuery,
        UsageSummaryObservation,
    },
    provider_credentials::{
        AuthorizationCommit, CredentialDetails, CredentialExportScope, CredentialImportCommit,
        CredentialImportResult, CredentialMutationResult, CredentialRotationCommit,
        PluginAccountListQuery, PluginAccountPage, ProviderExportCredentialInput,
    },
    quota_forecast::QuotaForecastHistory,
    settings::{AdminApiKey, AdminApiKeyMutation, ReplaceRuntimeSettings, RuntimeSettings},
};

/// 管理端可判定的持久化失败类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminStoreErrorKind {
    Invalid,
    NotFound,
    StaleRevision,
    DuplicateName,
    Conflict,
    Unavailable,
}

/// 隐藏数据库实现细节的持久化错误
#[derive(Debug, Clone, thiserror::Error)]
#[error("{resource} store operation failed: {message}")]
pub struct AdminStoreError {
    kind: AdminStoreErrorKind,
    resource: &'static str,
    message: String,
    source: Option<gateway_core::error::ErrorSource>,
    egress_rejection: Option<EgressRejection>,
}

impl AdminStoreError {
    #[must_use]
    pub fn new(
        kind: AdminStoreErrorKind,
        resource: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            resource,
            message: message.into(),
            source: None,
            egress_rejection: None,
        }
    }

    #[must_use]
    pub fn egress(resource: &'static str, rejection: EgressRejection) -> Self {
        let kind = match rejection {
            EgressRejection::InvalidRequest | EgressRejection::UrlNotCanonical => {
                AdminStoreErrorKind::Invalid
            }
            EgressRejection::AccountNotFound | EgressRejection::CommitNotFound => {
                AdminStoreErrorKind::NotFound
            }
            EgressRejection::LockTimeout | EgressRejection::StoreUnavailable => {
                AdminStoreErrorKind::Unavailable
            }
            EgressRejection::IdempotencyConflict
            | EgressRejection::WritesDisabled
            | EgressRejection::UnsupportedAccount
            | EgressRejection::AccountPredatesActivation
            | EgressRejection::PrimaryChanged
            | EgressRejection::PrimaryUnavailable
            | EgressRejection::GroupChanged
            | EgressRejection::PlanChanged
            | EgressRejection::EndpointConflict
            | EgressRejection::EndpointReserved
            | EgressRejection::GroupFull
            | EgressRejection::SettingsRevisionConflict => AdminStoreErrorKind::Conflict,
        };
        Self {
            egress_rejection: Some(rejection),
            ..Self::new(kind, resource, rejection.code())
        }
    }

    #[must_use]
    pub const fn egress_rejection(&self) -> Option<EgressRejection> {
        self.egress_rejection
    }

    /// 来源留在内部诊断链，公开消息不展开基础设施错误
    #[must_use]
    pub fn with_source(mut self, source: impl Into<gateway_core::error::ErrorSource>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// 清理失败不覆盖最初操作的分类与原因
    #[must_use]
    pub fn with_cleanup(mut self, cleanup: impl Into<gateway_core::error::ErrorSource>) -> Self {
        self.source = Some(gateway_core::error::ErrorSource::cleanup(
            self.source.take(),
            cleanup,
        ));
        self
    }

    #[must_use]
    pub const fn kind(&self) -> AdminStoreErrorKind {
        self.kind
    }

    #[must_use]
    pub const fn resource(&self) -> &'static str {
        self.resource
    }
}

pub type AdminStoreResult<T> = Result<T, AdminStoreError>;

/// 管理客户端依赖的出口操作结果分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressRejection {
    AccountNotFound,
    CommitNotFound,
    IdempotencyConflict,
    WritesDisabled,
    UnsupportedAccount,
    AccountPredatesActivation,
    PrimaryChanged,
    PrimaryUnavailable,
    GroupChanged,
    PlanChanged,
    EndpointConflict,
    EndpointReserved,
    GroupFull,
    SettingsRevisionConflict,
    InvalidRequest,
    UrlNotCanonical,
    LockTimeout,
    StoreUnavailable,
}

impl EgressRejection {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::AccountNotFound => "account_not_found",
            Self::CommitNotFound => "egress_commit_not_found",
            Self::IdempotencyConflict => "egress_idempotency_conflict",
            Self::WritesDisabled => "egress_writes_disabled",
            Self::UnsupportedAccount => "egress_unsupported_account",
            Self::AccountPredatesActivation => "egress_account_predates_activation",
            Self::PrimaryChanged => "egress_primary_changed",
            Self::PrimaryUnavailable => "egress_primary_unavailable",
            Self::GroupChanged => "egress_group_changed",
            Self::PlanChanged => "egress_plan_changed",
            Self::EndpointConflict => "egress_endpoint_conflict",
            Self::EndpointReserved => "egress_endpoint_reserved",
            Self::GroupFull => "egress_group_full",
            Self::SettingsRevisionConflict => "egress_settings_revision_conflict",
            Self::InvalidRequest => "egress_invalid_request",
            Self::UrlNotCanonical => "egress_url_not_canonical",
            Self::LockTimeout => "egress_lock_timeout",
            Self::StoreUnavailable => "egress_store_unavailable",
        }
    }
}

pub const EGRESS_MAX_POSITION: u16 = 31;
pub const EGRESS_HOST: &str = "127.0.0.1";
pub const EGRESS_PORTS: std::ops::RangeInclusive<u16> = 30000..=32767;

/// TCP 端点归属不受代理协议、认证或回环别名影响
#[must_use]
pub fn normalized_proxy_endpoint(value: &str) -> Option<(String, u16)> {
    let url = url::Url::parse(value).ok()?;
    // SOCKS 等非特殊 scheme 的 DNS 和 IPv4 主机按普通 URL 主机规则再解析
    let host = match url.host()? {
        url::Host::Domain(value) => url::Host::parse(value.trim_end_matches('.')).ok()?,
        url::Host::Ipv4(value) => url::Host::Ipv4(value),
        url::Host::Ipv6(value) => url::Host::Ipv6(value),
    };
    let host = match host {
        url::Host::Ipv4(value) if value.is_loopback() || value.is_unspecified() => {
            EGRESS_HOST.to_owned()
        }
        url::Host::Ipv6(value)
            if value.is_loopback()
                || value.is_unspecified()
                || value
                    .to_ipv4_mapped()
                    .is_some_and(|ip| ip.is_loopback() || ip.is_unspecified()) =>
        {
            EGRESS_HOST.to_owned()
        }
        url::Host::Domain(value) if value.eq_ignore_ascii_case("localhost") => {
            EGRESS_HOST.to_owned()
        }
        value => value.to_string(),
    };
    Some((host, url.port_or_known_default()?))
}

/// 成员表约束保证历史归属也位于永久保留的回环端口段内
#[must_use]
pub fn reserved_egress_port(proxy: &OutboundProxy) -> Option<u16> {
    let (host, port) = normalized_proxy_endpoint(proxy.expose_url())?;
    (host == EGRESS_HOST && EGRESS_PORTS.contains(&port)).then_some(port)
}

fn is_nonempty_unreserved(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-'))
}

/// 成员 URL 必须保留认证字节并使用规范的 HTTP 回环端点
#[must_use]
pub fn parse_egress_member_url(value: &str) -> Option<OutboundProxy> {
    if !(16..=512).contains(&value.len()) || !value.starts_with("http://") {
        return None;
    }
    let proxy = OutboundProxy::parse(value).ok()?;
    let endpoint = proxy.dial_endpoint();
    let url = url::Url::parse(value).ok()?;
    (proxy.expose_url() == value
        && endpoint.host() == EGRESS_HOST
        && EGRESS_PORTS.contains(&endpoint.port())
        && is_nonempty_unreserved(url.username())
        && url.password().is_some_and(is_nonempty_unreserved))
    .then_some(proxy)
}

/// 主出口和附加成员均按代理解析后的完整 URL 计算摘要
#[must_use]
pub fn egress_url_sha256(proxy: &OutboundProxy) -> String {
    hex::encode(Sha256::digest(proxy.expose_url().as_bytes()))
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressMemberExpectation {
    pub position: u16,
    pub endpoint: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressExpectedAccount {
    pub outbound_proxy_id: String,
    pub primary_url_sha256: String,
    pub plan_type: String,
    pub members: Vec<EgressMemberExpectation>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressMemberInput {
    pub position: u16,
    pub proxy_url: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressCommitInput {
    pub account_id: String,
    pub idempotency_key: String,
    pub expected: EgressExpectedAccount,
    pub add: Vec<EgressMemberInput>,
}

pub struct EgressAddition {
    pub position: u16,
    pub proxy: OutboundProxy,
}

pub struct EgressCommit {
    pub account_id: ProviderAccountId,
    pub idempotency_key: String,
    pub request_sha256: String,
    pub expected: EgressExpectedAccount,
    pub add: Vec<EgressAddition>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EgressMemberReceipt {
    pub position: u16,
    pub endpoint: String,
    pub url_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EgressReceipt {
    pub account_id: String,
    pub idempotency_key: String,
    pub replayed: bool,
    pub config_revision: Revision,
    pub members: Vec<EgressMemberReceipt>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressAccountsQuery {
    pub account_id: Option<String>,
    pub created_since: Option<DateTime<Utc>>,
    pub after_id: Option<String>,
    pub limit: Option<u16>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EgressAccountMember {
    #[serde(flatten)]
    pub member: EgressMemberReceipt,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EgressAccount {
    pub account_id: String,
    pub plan_type: Option<String>,
    pub created_at: DateTime<Utc>,
    pub enabled: bool,
    pub credential_revision: Revision,
    pub outbound_proxy_id: Option<String>,
    pub outbound_proxy_endpoint: Option<String>,
    pub primary_usable: bool,
    pub primary_url_sha256: Option<String>,
    pub members: Vec<EgressAccountMember>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EgressAccountsPage {
    pub items: Vec<EgressAccount>,
    pub next_after_id: Option<String>,
    pub activated_at: Option<DateTime<Utc>>,
    pub group_writes_enabled: bool,
    pub routing_enabled: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EgressSettings {
    pub group_writes_enabled: bool,
    pub routing_enabled: bool,
    pub activated_at: Option<DateTime<Utc>>,
    pub revision: Revision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateEgressSettings {
    pub expected_revision: u64,
    pub group_writes_enabled: Option<bool>,
    pub routing_enabled: Option<bool>,
}

/// 在持有密钥行锁时用 Provider 准备好的纯合并操作更新原有画像
pub type BatchClientKeyProfileMerger = Box<
    dyn Fn(&mut crate::model::client_keys::ProviderRequestProfileOverrides) -> AdminStoreResult<()>
        + Send
        + Sync,
>;

/// 目录查询在同一快照内筛选、解析订阅名称并分页
#[derive(Default)]
pub struct AccountListContext<'a> {
    pub runtime: AccountRuntimeSnapshot,
    pub plan_sort: Option<&'a dyn super::provider::AccountPlanSort>,
}

/// 账号目录与公共账号写操作
#[async_trait]
pub trait AccountStore:
    super::reset_credit_automation::ResetCreditAutomationStore + Send + Sync
{
    async fn egress_accounts(
        &self,
        _query: EgressAccountsQuery,
    ) -> AdminStoreResult<EgressAccountsPage> {
        Err(egress_store_unavailable())
    }

    async fn commit_egress(
        &self,
        _command: EgressCommit,
        _context: &MutationContext,
    ) -> AdminStoreResult<EgressReceipt> {
        Err(egress_store_unavailable())
    }

    async fn egress_receipt(&self, _key: &str) -> AdminStoreResult<Option<EgressReceipt>> {
        Err(egress_store_unavailable())
    }

    async fn egress_settings(&self) -> AdminStoreResult<EgressSettings> {
        Err(egress_store_unavailable())
    }

    async fn update_egress_settings(
        &self,
        _command: UpdateEgressSettings,
        _context: &MutationContext,
    ) -> AdminStoreResult<(EgressSettings, Revision)> {
        Err(egress_store_unavailable())
    }

    async fn antigravity_health_recheck_candidates(
        &self,
    ) -> AdminStoreResult<Vec<AntigravityHealthRecheckCandidate>> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "provider_account",
            "Antigravity health recheck candidates unavailable",
        ))
    }

    async fn clear_antigravity_health_after_probe(
        &self,
        _candidate: &AntigravityHealthRecheckCandidate,
        _observed_at: std::time::SystemTime,
    ) -> AdminStoreResult<bool> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "provider_account",
            "Antigravity health recheck clear unavailable",
        ))
    }

    async fn native_refresh_group_candidates(
        &self,
        _command: &NativeRefreshGroupMove,
    ) -> AdminStoreResult<Vec<NativeRefreshGroupCandidate>> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "provider_account",
            "native refresh observations unavailable",
        ))
    }

    async fn move_native_refresh_group_member(
        &self,
        _command: &NativeRefreshGroupMove,
        _candidate: &NativeRefreshGroupCandidate,
        _context: &MutationContext,
    ) -> AdminStoreResult<Option<Revision>> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "provider_account",
            "native refresh group update unavailable",
        ))
    }

    /// 插件回调按授权 Provider/账号在数据库过滤后做稳定 cursor 分页
    async fn list_plugin_accounts(
        &self,
        query: PluginAccountListQuery,
    ) -> AdminStoreResult<PluginAccountPage>;

    async fn list_accounts(
        &self,
        query: AccountListQuery,
        context: AccountListContext<'_>,
    ) -> AdminStoreResult<AccountPage>;

    async fn load_account(
        &self,
        account_id: &str,
        runtime: AccountRuntimeSnapshot,
    ) -> AdminStoreResult<Option<AccountPageItem>>;

    /// 批量读取指定账号与当前启用分组的交集，分组只用于授权筛选，不加载展示信息
    /// 不加载凭据正文或触发 Provider 查询
    async fn load_accounts_in_enabled_groups(
        &self,
        account_ids: &[gateway_core::account::ProviderAccountId],
        group_ids: &[gateway_core::routing::AccountGroupId],
    ) -> AdminStoreResult<Vec<crate::model::accounts::AccountRecord>> {
        if group_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut accounts = Vec::with_capacity(account_ids.len());
        for id in account_ids {
            if let Some(item) = self
                .load_account(id.as_str(), AccountRuntimeSnapshot::default())
                .await?
                && item
                    .account
                    .groups
                    .iter()
                    .any(|group| group.enabled && group_ids.contains(&group.id))
            {
                let mut account = item.account;
                account.groups.clear();
                accounts.push(account);
            }
        }
        Ok(accounts)
    }

    async fn account_exists(&self, account_id: &str) -> AdminStoreResult<bool>;

    /// 只读取账号记录，不加载运行配置、分组或额度展示
    async fn load_account_record(
        &self,
        account_id: &gateway_core::account::ProviderAccountId,
    ) -> AdminStoreResult<Option<crate::model::accounts::AccountRecord>>;

    async fn load_account_usage(
        &self,
        range: TimeRange,
        account_ids: &[String],
    ) -> AdminStoreResult<Vec<AccountUsage>>;

    async fn load_account_usage_by_windows(
        &self,
        windows: &[AccountUsageWindowQuery],
    ) -> AdminStoreResult<Vec<AccountUsageWindowResult>>;

    /// 近 24 小时至少两次独立过载请求的账号，以及第二新请求离开窗口的时间。
    async fn overload_expiries(&self) -> AdminStoreResult<BTreeMap<String, DateTime<Utc>>> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "provider_account",
            "Overload history unavailable",
        ))
    }

    /// 每个账号仅取指定窗口内最近一次完整交付的用量时间
    async fn account_last_used(
        &self,
        windows: &[AccountUsageWindowQuery],
    ) -> AdminStoreResult<BTreeMap<String, DateTime<Utc>>> {
        Ok(self
            .load_account_usage_by_windows(windows)
            .await?
            .into_iter()
            .filter_map(|row| row.usage.last_used_at.map(|at| (row.account_id, at)))
            .collect())
    }

    /// 按完成时间倒序读取一页保留的请求观测，不按本地计费结果筛选
    async fn quota_documents(
        &self,
        account: &gateway_core::account::ProviderAccountId,
        provider: &gateway_core::routing::ProviderKind,
        created_at: DateTime<Utc>,
        range: TimeRange,
        before: Option<&crate::model::quota_history::QuotaHistoryCursor>,
    ) -> AdminStoreResult<crate::model::quota_history::QuotaDocumentPage>;

    /// 从同一数据库语句取得截止快照的累计用量和有界历史观测
    async fn load_quota_forecast_history(
        &self,
        window: &AccountUsageWindowQuery,
    ) -> AdminStoreResult<QuotaForecastHistory>;

    async fn credential_details(
        &self,
        provider_kind: &gateway_core::routing::ProviderKind,
        account_id: &gateway_core::account::ProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>>;

    /// 插件按全局账号 ID 读取时，由数据库记录提供权威 Provider 归属
    async fn credential_details_by_id(
        &self,
        account_id: &gateway_core::account::ProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>>;

    /// 只读取所选账号的 Provider 和认证方式，缺失的 ID 不在结果中
    async fn credential_export_scopes(
        &self,
        account_ids: &[gateway_core::account::ProviderAccountId],
    ) -> AdminStoreResult<BTreeMap<String, CredentialExportScope>>;

    /// 按请求顺序读取凭据，同时复核每个账号仍属于获准的 Provider 和认证方式
    async fn load_credentials_for_export(
        &self,
        provider_kind: &gateway_core::routing::ProviderKind,
        accounts: &[(gateway_core::account::ProviderAccountId, String)],
    ) -> AdminStoreResult<Vec<ProviderExportCredentialInput>>;

    /// 插件凭据读取只接收账号 ID，不接受调用方另行声明 Provider
    async fn load_credential_for_plugin(
        &self,
        account_id: &gateway_core::account::ProviderAccountId,
    ) -> AdminStoreResult<Option<ProviderExportCredentialInput>>;

    async fn commit_credential_import(
        &self,
        command: CredentialImportCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialImportResult>;

    async fn commit_authorization(
        &self,
        command: AuthorizationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<crate::model::provider_credentials::AuthorizationCommitResult>;

    /// 已提交的授权结果独立于 Redis 临时状态；只有原管理员身份可读
    async fn authorization_receipt(
        &self,
        key: &crate::model::provider_credentials::AuthorizationReceiptKey,
    ) -> AdminStoreResult<Option<crate::model::provider_credentials::CredentialMutationResult>>;

    async fn commit_credential_rotation(
        &self,
        command: CredentialRotationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult>;

    async fn commit_credential_refresh(
        &self,
        command: CredentialRotationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult>;

    async fn update_account(
        &self,
        command: UpdateAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult>;

    async fn recover_account(
        &self,
        account_id: &gateway_core::account::ProviderAccountId,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult>;

    async fn batch_update_accounts(
        &self,
        command: BatchUpdateAccounts,
        pauses: crate::model::accounts::PreparedQuotaPauses,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountsUpdateResult>;

    async fn delete_accounts(
        &self,
        command: DeleteAccounts,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;

    async fn record_credential_export(
        &self,
        account_ids: &[gateway_core::account::ProviderAccountId],
        context: &MutationContext,
    ) -> AdminStoreResult<()>;
}

fn egress_store_unavailable() -> AdminStoreError {
    AdminStoreError::egress("account egress", EgressRejection::StoreUnavailable)
}

/// 可丢失账号运行态的管理读端口；跨存储编排由 Admin application service 拥有
#[async_trait]
pub trait AccountRuntimeStore: Send + Sync {
    async fn account_concurrency(
        &self,
        account_id: &str,
        offset: u64,
        limit: u32,
    ) -> AdminStoreResult<crate::model::accounts::AccountConcurrencyPage>;

    async fn active_rate_limits(&self) -> AdminStoreResult<AccountRuntimeSnapshot>;

    async fn account_runtime(
        &self,
        account_ids: &[String],
    ) -> AdminStoreResult<AccountRuntimeSnapshot>;

    /// 只需账号可用状态时不读取在途租约，避免池规模放大容量查询
    async fn account_rate_limits(
        &self,
        account_ids: &[String],
    ) -> AdminStoreResult<AccountRuntimeSnapshot> {
        self.account_runtime(account_ids).await
    }

    /// 账号错误保护中的账号与其冻结快照；临时限流不包含在内
    async fn active_freezes(
        &self,
    ) -> AdminStoreResult<BTreeMap<String, crate::model::accounts::AccountFreeze>>;

    /// 仅当冻结快照仍匹配时解除或顺延；旧探测不得覆盖手动恢复或新一轮冻结
    async fn finish_freeze(
        &self,
        account_id: &str,
        expected: &crate::model::accounts::AccountFreeze,
        postpone_until: Option<DateTime<Utc>>,
    ) -> AdminStoreResult<bool>;
}

/// 控制面凭据、统一会话、登录限流与管理员安全审计
#[async_trait]
pub trait AuthStore: Send + Sync {
    async fn load_password_hash(&self, admin_user_id: &str) -> AdminStoreResult<Option<String>>;

    /// 密码更新与审计必须在同一事务提交；旧哈希不匹配时不写入
    async fn change_password(
        &self,
        admin_user_id: &str,
        expected_hash: &str,
        password_hash: &str,
        audit: AdminAuditEvent,
    ) -> AdminStoreResult<bool>;

    async fn create_password_hash_if_absent(
        &self,
        admin_user_id: &str,
        password_hash: &str,
    ) -> AdminStoreResult<bool>;

    async fn load_admin_api_key(&self) -> AdminStoreResult<Option<AdminApiKey>>;

    async fn load_session(&self, session_id: &str) -> AdminStoreResult<Option<AuthSession>>;

    async fn store_session(&self, session_id: &str, session: &AuthSession) -> AdminStoreResult<()>;

    /// 原子替换或撤销仍匹配的会话并返回当前值；过期或退出后不重新创建
    async fn compare_exchange_session(
        &self,
        session_id: &str,
        expected: &AuthSession,
        replacement: Option<&AuthSession>,
    ) -> AdminStoreResult<Option<AuthSession>>;

    async fn delete_session(&self, session_id: &str) -> AdminStoreResult<Option<AuthSession>>;

    async fn client_key_enabled(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<bool>;

    /// 原子消费来源桶与全局桶的一次登录尝试；被拒绝时返回建议重试间隔
    async fn consume_login_attempt(
        &self,
        source_ip: IpAddr,
        source_limit: u32,
        global_limit: u32,
        window: Duration,
    ) -> AdminStoreResult<Option<Duration>>;

    async fn append_audit_event(&self, event: AdminAuditEvent) -> AdminStoreResult<()>;
}

/// Client API Key 资料读取与管理写入
#[async_trait]
pub trait ClientKeyStore: Send + Sync {
    async fn client_key_budget(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Option<gateway_core::engine::budget::ClientBudgetStatus>>;

    async fn budget_reference_accounts(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
        search: &str,
        after: &str,
    ) -> AdminStoreResult<BudgetReferenceAccountPage>;

    async fn client_key_budget_window(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
        period: ClientKeyBudgetWindowPeriod,
    ) -> AdminStoreResult<ClientKeyBudgetWindow>;

    async fn set_client_key_budget_window(
        &self,
        command: SetClientKeyBudgetWindow,
        origin: ClientKeyBudgetMutationOrigin,
        context: &MutationContext,
    ) -> AdminStoreResult<u64>;

    /// 按已验证的 ID 读取资料，不读取完整明文 Key
    async fn get_client_key(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Option<ClientKeyRecord>>;

    async fn list_client_key_options(
        &self,
        query: ClientKeyOptionsQuery,
    ) -> AdminStoreResult<ClientKeyOptionsPage>;

    async fn list_client_keys(&self, query: ClientKeyListQuery) -> AdminStoreResult<ClientKeyPage>;

    async fn reveal_client_key(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Option<ClientKeySecret>>;

    async fn create_client_key(
        &self,
        command: NewClientKey,
        context: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)>;

    async fn update_client_key(
        &self,
        command: UpdateClientKey,
        context: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)>;

    async fn batch_update_client_keys(
        &self,
        command: BatchUpdateClientKeys,
        merge_profiles: BatchClientKeyProfileMerger,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;

    async fn set_client_key_enabled(
        &self,
        command: SetClientKeyEnabled,
        context: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)>;

    async fn delete_client_key(
        &self,
        command: DeleteClientKey,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision>;

    /// 局部更新预算上限，保留其他策略和账本；无变化时不产生配置版本或审计
    async fn update_client_key_budget_limits(
        &self,
        command: UpdateClientKeyBudgetLimits,
        origin: ClientKeyBudgetMutationOrigin,
        context: &MutationContext,
    ) -> AdminStoreResult<Option<Revision>>;

    /// 仅修改运行时账本并原子记录审计，不推进配置版本
    async fn reset_client_key_budget(
        &self,
        command: ResetClientKeyBudget,
        origin: ClientKeyBudgetMutationOrigin,
        context: &MutationContext,
    ) -> AdminStoreResult<()>;
}

/// 跨 Provider 的账号分组管理事务
#[async_trait]
pub trait AccountGroupStore: Send + Sync {
    async fn list_account_groups(
        &self,
        query: AccountGroupListQuery,
    ) -> AdminStoreResult<AccountGroupPage>;

    async fn list_account_group_options(
        &self,
        query: AccountGroupListQuery,
    ) -> AdminStoreResult<AccountGroupOptionsPage>;

    async fn load_account_group_members(
        &self,
        group_ids: &[gateway_core::routing::AccountGroupId],
    ) -> AdminStoreResult<Vec<AccountGroupMemberFact>>;

    async fn create_account_group(
        &self,
        command: NewAccountGroup,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation>;

    async fn update_account_group(
        &self,
        command: UpdateAccountGroup,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation>;

    async fn set_account_group_enabled(
        &self,
        command: SetAccountGroupEnabled,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation>;

    /// 仍有 API Key 引用分组时返回 Conflict
    async fn delete_account_group(
        &self,
        command: DeleteAccountGroup,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountGroupMutation>;
}

/// 后台投影复用 Admin 与 Provider 的费用规则，Store 不重新解释价格
pub trait UsageBillingProjector: Send + Sync {
    fn project(
        &self,
        fact: &UsageCalculatedBillingFact,
    ) -> Result<UsageBillingProjection, crate::model::AdminError>;
}

/// 用量、趋势、诊断与运维错误的只读能力
#[async_trait]
pub trait ObservabilityStore: Send + Sync {
    /// 读取实现声明的总预算，缓存等待沿用同一配置，避免外层提前截断
    fn query_timeout(&self) -> std::time::Duration;

    /// 缓存必须与删除和后台投影提交的版本一致
    async fn analytics_cache_generation(&self) -> AdminStoreResult<u64>;

    /// 返回历史统计区间和指定观测时刻下的实时账号状态
    async fn dashboard_summary(
        &self,
        query: DashboardQuery,
        observed_at: DateTime<Utc>,
    ) -> AdminStoreResult<DashboardObservation>;

    async fn dashboard_trend(
        &self,
        range: TimeRange,
        granularity: Granularity,
    ) -> AdminStoreResult<Vec<RequestMetricPoint>>;

    async fn client_key_statistics(
        &self,
        range: TimeRange,
        id: &gateway_core::policy::ClientApiKeyId,
        query: crate::model::observability::KeyUsageMetric,
    ) -> AdminStoreResult<crate::model::observability::KeyStatisticsOverview>;

    async fn client_key_models(
        &self,
        range: TimeRange,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Vec<crate::model::observability::KeyModelRow>>;

    async fn usage_trend(
        &self,
        range: TimeRange,
        filter: UsageFilter,
        granularity: Granularity,
    ) -> AdminStoreResult<Vec<RequestMetricPoint>>;

    /// 同一读取快照中的汇总、趋势和已投影情景费用
    /// 不需要并发时关闭 include_concurrency，返回空并发序列并跳过明细计算
    async fn usage_insights_observation(
        &self,
        range: TimeRange,
        filter: UsageFilter,
        granularity: Granularity,
        include_concurrency: bool,
    ) -> AdminStoreResult<UsageInsightsObservation>;

    /// 只读取所选指标及其可见汇总依赖，未选择的字段不供业务层消费
    async fn usage_metric_observation(
        &self,
        range: TimeRange,
        filter: UsageFilter,
        granularity: Granularity,
        metric: UsageInsightMetric,
    ) -> AdminStoreResult<UsageInsightsObservation>;

    async fn list_usage_records(&self, query: UsageQuery) -> AdminStoreResult<UsagePage>;

    async fn usage_record_detail(&self, request_id: &str) -> AdminStoreResult<UsageDetail>;

    async fn usage_summary(
        &self,
        range: TimeRange,
        filter: UsageFilter,
    ) -> AdminStoreResult<UsageSummaryObservation>;

    async fn usage_diagnostics(
        &self,
        range: TimeRange,
        filter: UsageFilter,
        dimension: DiagnosticDimension,
        limit: u16,
    ) -> AdminStoreResult<DiagnosticsObservation>;

    async fn list_ops_errors(&self, query: OpsErrorQuery) -> AdminStoreResult<OpsErrorPage>;

    /// 按精确目标读取受控错误，不受列表时间窗口与当前页面影响
    async fn diagnostic_errors(
        &self,
        target: &crate::model::diagnostics::DiagnosticTarget,
        limit: u16,
    ) -> AdminStoreResult<Vec<crate::model::observability::OpsError>>;
}

/// Runtime settings 与管理员 API Key 写入
#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn load_pricing(&self) -> AdminStoreResult<crate::model::pricing::StoredPricing>;
    async fn sync_pricing(
        &self,
        changes: crate::model::pricing::PricingSyncChanges,
        context: &MutationContext,
    ) -> AdminStoreResult<crate::model::Revision>;
    async fn update_pricing(
        &self,
        command: crate::model::pricing::UpdatePricing,
        context: &MutationContext,
    ) -> AdminStoreResult<crate::model::Revision>;

    async fn load_runtime_settings(&self) -> AdminStoreResult<RuntimeSettings>;

    async fn admin_api_key_exists(&self) -> AdminStoreResult<bool>;

    async fn replace_runtime_settings(
        &self,
        command: ReplaceRuntimeSettings,
        context: &MutationContext,
    ) -> AdminStoreResult<RuntimeSettings>;

    async fn replace_admin_api_key(
        &self,
        key: AdminApiKey,
        context: &MutationContext,
    ) -> AdminStoreResult<AdminApiKeyMutation>;

    async fn delete_admin_api_key(
        &self,
        context: &MutationContext,
    ) -> AdminStoreResult<AdminApiKeyMutation>;
}

/// 账号目录、运行态与分组所需的 Store 能力集合
#[derive(Clone)]
pub struct AdminAccountStorePorts {
    accounts: Arc<dyn AccountStore>,
    runtime: Arc<dyn AccountRuntimeStore>,
    groups: Arc<dyn AccountGroupStore>,
    schedules: Arc<dyn super::account_schedules::AccountScheduleStore>,
    proxies: Arc<dyn super::proxy::ProxyStore>,
}

impl AdminAccountStorePorts {
    #[must_use]
    pub fn new(
        accounts: Arc<dyn AccountStore>,
        runtime: Arc<dyn AccountRuntimeStore>,
        groups: Arc<dyn AccountGroupStore>,
        schedules: Arc<dyn super::account_schedules::AccountScheduleStore>,
        proxies: Arc<dyn super::proxy::ProxyStore>,
    ) -> Self {
        Self {
            accounts,
            runtime,
            groups,
            schedules,
            proxies,
        }
    }
}

/// 管理用例所需能力的封闭集合
///
/// 字段保持私有，每个 getter 只交出一种明确能力
/// 该类型不提供通用拆包入口
#[derive(Clone)]
pub struct AdminStorePorts {
    accounts: AdminAccountStorePorts,
    auth: Arc<dyn AuthStore>,
    client_keys: Arc<dyn ClientKeyStore>,
    observability: Arc<dyn ObservabilityStore>,
    settings: Arc<dyn SettingsStore>,
    backup: BackupStorePorts,
    plugins: Arc<dyn super::plugins::PluginStore>,
    plugin_state: Arc<dyn super::plugins::PluginStateStore>,
    plugin_resources: Arc<dyn super::plugin_resources::PluginResourceStore>,
    usage_data: Arc<dyn super::usage_data::UsageDataStore>,
    fleet: Option<Arc<dyn super::fleet::FleetStore>>,
}

impl AdminStorePorts {
    #[must_use]
    pub fn with_fleet(mut self, fleet: Arc<dyn super::fleet::FleetStore>) -> Self {
        self.fleet = Some(fleet);
        self
    }

    #[must_use]
    pub fn fleet(&self) -> Option<Arc<dyn super::fleet::FleetStore>> {
        self.fleet.as_ref().map(Arc::clone)
    }

    #[must_use]
    pub fn usage_data(&self) -> Arc<dyn super::usage_data::UsageDataStore> {
        self.usage_data.clone()
    }

    #[must_use]
    pub fn plugin_resources(&self) -> Arc<dyn super::plugin_resources::PluginResourceStore> {
        self.plugin_resources.clone()
    }

    #[must_use]
    pub fn plugins(&self) -> Arc<dyn super::plugins::PluginStore> {
        Arc::clone(&self.plugins)
    }

    #[must_use]
    pub fn plugin_state(&self) -> Arc<dyn super::plugins::PluginStateStore> {
        Arc::clone(&self.plugin_state)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "组合根需显式注入各领域窄端口，不能用服务定位器隐藏依赖"
    )]
    #[must_use]
    pub fn new(
        accounts: AdminAccountStorePorts,
        auth: Arc<dyn AuthStore>,
        client_keys: Arc<dyn ClientKeyStore>,
        observability: Arc<dyn ObservabilityStore>,
        settings: Arc<dyn SettingsStore>,
        backup: BackupStorePorts,
        plugins: Arc<dyn super::plugins::PluginStore>,
        plugin_state: Arc<dyn super::plugins::PluginStateStore>,
        plugin_resources: Arc<dyn super::plugin_resources::PluginResourceStore>,
        usage_data: Arc<dyn super::usage_data::UsageDataStore>,
    ) -> Self {
        Self {
            accounts,
            auth,
            client_keys,
            observability,
            settings,
            backup,
            plugins,
            plugin_state,
            plugin_resources,
            usage_data,
            fleet: None,
        }
    }

    #[must_use]
    pub fn accounts(&self) -> Arc<dyn AccountStore> {
        self.accounts.accounts.clone()
    }

    #[must_use]
    pub fn account_runtime(&self) -> Arc<dyn AccountRuntimeStore> {
        self.accounts.runtime.clone()
    }

    #[must_use]
    pub fn account_schedules(&self) -> Arc<dyn super::account_schedules::AccountScheduleStore> {
        self.accounts.schedules.clone()
    }

    #[must_use]
    pub fn account_groups(&self) -> Arc<dyn AccountGroupStore> {
        self.accounts.groups.clone()
    }

    #[must_use]
    pub fn proxies(&self) -> Arc<dyn super::proxy::ProxyStore> {
        self.accounts.proxies.clone()
    }

    #[must_use]
    pub fn auth(&self) -> Arc<dyn AuthStore> {
        self.auth.clone()
    }

    #[must_use]
    pub fn client_keys(&self) -> Arc<dyn ClientKeyStore> {
        self.client_keys.clone()
    }

    #[must_use]
    pub fn observability(&self) -> Arc<dyn ObservabilityStore> {
        self.observability.clone()
    }

    #[must_use]
    pub fn settings(&self) -> Arc<dyn SettingsStore> {
        self.settings.clone()
    }

    #[must_use]
    pub fn backup(&self) -> BackupStorePorts {
        self.backup.clone()
    }
}
