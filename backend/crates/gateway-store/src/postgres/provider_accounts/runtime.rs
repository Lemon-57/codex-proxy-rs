//! 概览所需的账号状态与并发事实

use gateway_admin::model::{Revision, observability::DashboardAccount};

// 账号列表和详情必须保留 Provider 感知投影：
// Antigravity OAuth 已确认封禁在禁用后仍显示为错误，不能退化为普通禁用
pub(crate) fn account_directory_projection(
    account: &gateway_admin::model::accounts::AccountRecord,
    runtime: &gateway_admin::model::accounts::AccountRuntimeSnapshot,
    now: std::time::SystemTime,
) -> (
    gateway_core::account::AccountStatusProjection,
    Vec<gateway_core::provider_ports::ProviderScopedCooldown>,
) {
    let cooldown = runtime.cooldown.get(&account.id).copied();
    let mut projection = gateway_core::account::resolve_provider_account_status(
        &gateway_core::account::AccountStatusFacts {
            quota_paused: account.quota_paused,
            enabled: account.enabled,
            credential_state: account.credential_state,
            access_token_expires_at: account.access_token_expires_at.map(Into::into),
            quota: account.quota,
            cooldown,
            last_error_reason: account.last_error_reason,
            last_error_message: account.last_error_message.clone(),
        },
        now,
        account.provider_kind.as_str(),
        &account.authentication_kind,
    );
    let model_cooldowns = runtime
        .model_cooldowns
        .get(&account.id)
        .map(|models| {
            models
                .iter()
                .filter(|cooldown| {
                    cooldown.credential_revision().get() == account.credential_revision.get()
                        && cooldown.until() > now
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !model_cooldowns.is_empty()
        && matches!(
            projection.status,
            gateway_core::account::AccountStatus::Normal
                | gateway_core::account::AccountStatus::QuotaPaused
        )
    {
        projection.status = gateway_core::account::AccountStatus::RateLimited;
    }
    (projection, model_cooldowns)
}

pub(crate) async fn load_account_statuses<'e, E: sqlx::Executor<'e, Database = sqlx::Postgres>>(
    executor: E,
) -> crate::StoreResult<Vec<DashboardAccount>> {
    use super::rows::{account_status_facts_from_row, get};
    let rows = sqlx::query(
        "select id, provider_kind, plan_type, enabled, quota_paused, concurrency_limit, credential_revision, quota_observed_at, credential_state, access_token_expires_at,
                quota_access_state, quota_evidence, quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_limit_window_minutes,
                last_error_reason, last_error_message
         from provider_accounts",
    )
    .fetch_all(executor)
    .await
    .map_err(|source| crate::postgres_unavailable("load account status facts", source))?;
    rows.iter()
        .map(|row| {
            let concurrency_limit = get::<Option<i64>>(row, "concurrency_limit")?
                .map(|value| {
                    u32::try_from(value)
                        .ok()
                        .and_then(gateway_core::account::AccountConcurrencyLimit::new)
                        .ok_or_else(|| super::invalid("invalid concurrency_limit"))
                })
                .transpose()?;
            let revision = super::to_u64(get(row, "credential_revision")?)?;
            Ok(DashboardAccount {
                credential_revision: Revision::new(revision)
                    .map_err(|_| super::invalid("invalid credential revision"))?,
                quota_version: if concurrency_limit.is_none() {
                    super::quota_version_from_row(row)?
                } else {
                    None
                },
                id: get(row, "id")?,
                provider_kind: get(row, "provider_kind")?,
                plan_type: get(row, "plan_type")?,
                concurrency_limit,
                facts: account_status_facts_from_row(row)?,
            })
        })
        .collect()
}
