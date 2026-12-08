//! Codex 定时与 401 即时刷新，共用 Redis 租约和凭据 CAS

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use futures::{StreamExt as _, stream};
use gateway_core::account::{
    AccountErrorReason, AutomaticRefreshOutcome, CredentialRevision, CredentialState,
    ProviderAccount, ProviderAccountId, ProviderRefreshQuery, state_rank,
};
use gateway_core::diagnostics::OperationalDiagnostics;
use gateway_core::error::{ErrorSource, StoreError as CoreStoreError};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::provider_ports::{
    ProviderCredentialStatePort, ProviderLeaseAcquisition, ProviderLeasePort, ProviderLeaseRequest,
    ProviderRefreshCapacityRequest, ProviderRefreshLeaseRequest, ProviderRefreshPolicy,
    ProviderRuntimePolicyPort, ProviderStoreError, provider_refresh_backoff_at,
    provider_refresh_retry_at,
};
use gateway_core::routing::ProviderKind;
use secrecy::ExposeSecret;
use thiserror::Error;

use super::admin::{RtProfilePolicy, verify_replacement_claims};
use super::egress::dial_proxy;
use super::recovery_log::{CodexOAuthRecoveryOperation, record_oauth_recovery};
use super::repository::{CodexCredentialRepository, CredentialRepositoryError};
use super::token_client::{RefreshFailure, RefreshUpstreamFailure, TokenPair, TokenRefresher};
use super::types::{CodexOAuthSecret, decode_jwt_payload};

const PROVIDER_NAME: &str = "openai";
const MAX_REFRESH_BATCH: u32 = 1_000;
/// 连续失败计数窗口；每次瞬态失败刷新该 TTL，静默满窗后计数过期归零
const REFRESH_BACKOFF_WINDOW: Duration = Duration::from_secs(30 * 60);
/// 窗口内先执行五次指数退避，再进入固定恢复周期
const REFRESH_BACKOFF_MAX_ATTEMPTS: u32 = 5;
/// 耗尽指数退避后的 OAuth 恢复周期
const REFRESH_RECOVERY_DELAY: Duration = Duration::from_secs(10 * 60);
/// 过期 AT 仍允许 RT 恢复的最长窗口
const REFRESH_RECOVERY_WINDOW: Duration = Duration::from_secs(2 * 60 * 60);

pub(super) async fn refresh_stored_token(
    repository: &CodexCredentialRepository,
    refresher: &dyn TokenRefresher,
    diagnostics: &dyn OperationalDiagnostics,
    account: &ProviderAccount,
    refresh_token: &str,
    operation: &'static str,
) -> Result<Result<TokenPair, RefreshFailure>, CredentialRepositoryError> {
    // 在持有刷新租约后先重读一次当前账号状态，避免使用取租约前已过期的 RT 或旧出口代理
    let current = repository.store().get_account(account.id()).await?;
    if !current.is_some_and(|current| {
        current.provider() == account.provider()
            && current.revision() == account.revision()
            && current.credential_state() == account.credential_state()
            && current.outbound_proxy() == account.outbound_proxy()
            && current.egress_blocked() == account.egress_blocked()
    }) {
        return Err(CredentialRepositoryError::RevisionConflict(None));
    }
    let mut confirming = false;
    loop {
        let result = refresher
            .refresh_with_proxy(refresh_token, dial_proxy(account))
            .await;
        let Err(failure) = &result else {
            return Ok(result);
        };
        super::diagnostics::record_refresh_failure(diagnostics, account, operation, failure).await;
        let current = repository.store().get_account(account.id()).await?;
        if !current.is_some_and(|current| {
            current.provider() == account.provider()
                && current.revision() == account.revision()
                && current.credential_state() == account.credential_state()
                && current.outbound_proxy() == account.outbound_proxy()
                && current.egress_blocked() == account.egress_blocked()
        }) {
            return Err(CredentialRepositoryError::RevisionConflict(None));
        }
        let is_reconfirmable_401 = matches!(
            failure,
            RefreshFailure::InvalidGrant { upstream: Some(upstream), .. }
                if upstream.status() == reqwest::StatusCode::UNAUTHORIZED.as_u16()
                    && upstream.code().is_some_and(|code| {
                        code.eq_ignore_ascii_case("refresh_token_expired")
                            || code.eq_ignore_ascii_case("refresh_token_invalidated")
                    })
        );
        if confirming || !is_reconfirmable_401 {
            return Ok(result);
        }
        confirming = true;
    }
}

pub(super) fn verified_refresh_plan(
    account: &ProviderAccount,
    previous: &CodexOAuthSecret,
    tokens: &TokenPair,
) -> Option<String> {
    account
        .upstream_user_id()
        .filter(|value| !value.is_empty())?;
    account
        .upstream_account_id()
        .filter(|value| !value.is_empty())?;
    let prior = previous.id_token.as_ref().unwrap_or(&previous.access_token);
    let prior_claims = decode_jwt_payload::<serde_json::Value>(prior.expose_secret()).ok()?;
    let subject = prior_claims["sub"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    let access_token = tokens.access_token.as_deref()?;
    if access_token == previous.access_token.expose_secret() {
        return None;
    }
    let access = verify_replacement_claims(
        account,
        access_token,
        subject,
        false,
        RtProfilePolicy::MatchWorkspace,
    )
    .ok()?;
    let plan = access.chatgpt_plan_type?.to_ascii_lowercase();
    if plan.is_empty()
        || plan == "unknown"
        || plan.len() > 128
        || !plan
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    if let Some(identity) = tokens.id_token.as_deref() {
        let claims = verify_replacement_claims(
            account,
            identity,
            subject,
            true,
            RtProfilePolicy::MatchWorkspace,
        )
        .ok()?;
        if !claims
            .chatgpt_plan_type
            .as_deref()?
            .eq_ignore_ascii_case(&plan)
        {
            return None;
        }
    }
    Some(plan)
}

pub(crate) fn refresh_recovery_deadline(
    access_token_expires_at: Option<SystemTime>,
) -> Option<SystemTime> {
    access_token_expires_at.and_then(|expires_at| expires_at.checked_add(REFRESH_RECOVERY_WINDOW))
}

fn refresh_recovery_window_exhausted(
    access_token_expires_at: Option<SystemTime>,
    now: SystemTime,
) -> bool {
    refresh_recovery_deadline(access_token_expires_at).is_some_and(|deadline| deadline <= now)
}

fn bounded_refresh_retry_at(
    retry_at: SystemTime,
    access_token_expires_at: Option<SystemTime>,
    observed_at: SystemTime,
) -> SystemTime {
    let mut bounded = retry_at;
    if let Some(expires_at) = access_token_expires_at
        && expires_at > observed_at
        && bounded > expires_at
    {
        bounded = expires_at;
    }
    if let Some(deadline) = refresh_recovery_deadline(access_token_expires_at)
        && bounded > deadline
    {
        bounded = deadline;
    }
    bounded
}

fn oauth_refresh_retry_at(
    account_id: &ProviderAccountId,
    access_token_expires_at: Option<SystemTime>,
    observed_at: SystemTime,
    attempt: u32,
    reason: &'static str,
) -> Result<SystemTime, ProviderStoreError> {
    let retry_at = if attempt <= REFRESH_BACKOFF_MAX_ATTEMPTS {
        provider_refresh_backoff_at(account_id, observed_at, attempt, reason)?
    } else {
        provider_refresh_retry_at(account_id, observed_at, REFRESH_RECOVERY_DELAY, reason)?
    };
    Ok(bounded_refresh_retry_at(
        retry_at,
        access_token_expires_at,
        observed_at,
    ))
}

fn log_refresh_deferred(
    account_id: &ProviderAccountId,
    access_token_expires_at: Option<SystemTime>,
    attempt: u32,
    reason: &'static str,
    upstream: Option<&RefreshUpstreamFailure>,
    retry_at: SystemTime,
) {
    tracing::warn!(
        account_id = %account_id,
        attempt,
        reason,

        upstream_status = ?upstream.map(RefreshUpstreamFailure::status),



        retry_at = %DateTime::<Utc>::from(retry_at),
        access_token_expires_at = ?access_token_expires_at.map(DateTime::<Utc>::from),
        recovery_deadline = ?refresh_recovery_deadline(access_token_expires_at)
            .map(DateTime::<Utc>::from),
        "OpenAI OAuth refresh deferred"
    );
}

struct RefreshFailureContext<'a> {
    observed_at: SystemTime,
    reason: &'static str,
    message: Option<String>,
    upstream: Option<&'a RefreshUpstreamFailure>,
}

impl<'a> RefreshFailureContext<'a> {
    const fn new(
        observed_at: SystemTime,
        reason: &'static str,
        message: Option<String>,
        upstream: Option<&'a RefreshUpstreamFailure>,
    ) -> Self {
        Self {
            observed_at,
            reason,
            message,
            upstream,
        }
    }
}

pub struct DueCodexCredential {
    pub account: ProviderAccount,
    pub secret: CodexOAuthSecret,
}

impl std::fmt::Debug for DueCodexCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DueCodexCredential")
            .field("account", &self.account)
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexCredentialRefreshOutcome {
    Refreshed {
        account_id: String,
        credential_revision: u64,
    },
    Invalidated {
        account_id: String,
    },
    Banned {
        account_id: String,
    },
    Transient {
        account_id: String,
    },
    LeaseUnavailable {
        account_id: String,
    },
    Stale {
        account_id: String,
    },
    Failed {
        account_id: String,
    },
}

#[derive(Debug, Error)]
pub enum CodexCredentialRefreshError {
    #[error(transparent)]
    Repository(#[from] CredentialRepositoryError),
    #[error(transparent)]
    Lease(#[from] ProviderStoreError),
    #[error("provider account store is unavailable")]
    Store(#[from] CoreStoreError),
    #[error("Codex refresh response is invalid")]
    InvalidRefreshResponse,
}

pub struct CodexCredentialRefreshService {
    repository: CodexCredentialRepository,
    refresher: Arc<dyn TokenRefresher>,
    leases: Arc<dyn ProviderLeasePort>,
    credential_state: Arc<dyn ProviderCredentialStatePort>,
    runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
    diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
}

impl CodexCredentialRefreshService {
    pub fn new(
        repository: CodexCredentialRepository,
        refresher: Arc<dyn TokenRefresher>,
        leases: Arc<dyn ProviderLeasePort>,
        credential_state: Arc<dyn ProviderCredentialStatePort>,
        runtime_policy: Arc<dyn ProviderRuntimePolicyPort>,
        diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
    ) -> Self {
        Self {
            repository,
            refresher,
            leases,
            credential_state,
            runtime_policy,
            diagnostics,
        }
    }

    pub async fn refresh_due(
        &self,
    ) -> Result<Vec<CodexCredentialRefreshOutcome>, CodexCredentialRefreshError> {
        self.refresh_due_until(&CancellationToken::new()).await
    }

    pub async fn refresh_due_until(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CodexCredentialRefreshOutcome>, CodexCredentialRefreshError> {
        self.refresh_batch(&BTreeSet::new(), cancellation).await
    }

    pub async fn refresh_due_excluding(
        &self,
        excluded: &BTreeSet<ProviderAccountId>,
    ) -> Result<Vec<CodexCredentialRefreshOutcome>, CodexCredentialRefreshError> {
        self.refresh_batch(excluded, &CancellationToken::new())
            .await
    }

    async fn refresh_batch(
        &self,
        excluded: &BTreeSet<ProviderAccountId>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CodexCredentialRefreshOutcome>, CodexCredentialRefreshError> {
        let load_candidates = async {
            let policy = self.runtime_policy.load_refresh_policy().await?;
            let (due, outcomes) = self.list_due_refresh(excluded, policy).await?;
            Ok::<_, CodexCredentialRefreshError>((policy, due, outcomes))
        };
        let Some(batch) = cancellation.run_until_cancelled(load_candidates).await else {
            return Ok(Vec::new());
        };
        let (policy, due, mut outcomes) = batch?;
        outcomes.reserve(due.len());
        // 停止领取新账号，已发出的令牌交换继续写回
        let candidates = due.into_iter().take_while(|_| !cancellation.is_cancelled());
        let refreshed = stream::iter(candidates.map(|credential| async move {
            let account_id = credential.account.id().to_string();
            let snapshot =
                gateway_core::account::AccountHistorySnapshot::from_account(&credential.account);
            (
                account_id,
                self.refresh_one_with_policy(credential, policy).await,
                snapshot,
            )
        }))
        .buffer_unordered(policy.concurrency().get() as usize)
        .collect::<Vec<_>>()
        .await;
        for (account_id, result, snapshot) in refreshed {
            match result {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    let mut failure = gateway_core::diagnostics::OperationalFailure::new(
                        "oauth",
                        "scheduled_refresh",
                        "refresh_storage",
                        "OpenAI OAuth refresh attempt failed",
                    );
                    failure.account_id = ProviderAccountId::new(account_id.clone()).ok();
                    failure.account_snapshot = Some(snapshot);
                    failure.details = gateway_core::error::ErrorDetails::capture(
                        Some(&ErrorSource::new(error)),
                        None,
                        false,
                    );
                    if self.diagnostics.record_failure(failure).await.is_err() {
                        tracing::warn!(account_id = %account_id, "OAuth diagnostic could not be recorded");
                    }
                    outcomes.push(CodexCredentialRefreshOutcome::Failed { account_id });
                }
            }
        }
        Ok(outcomes)
    }
    async fn refresh_one_with_policy(
        &self,
        due: DueCodexCredential,
        policy: ProviderRefreshPolicy,
    ) -> Result<CodexCredentialRefreshOutcome, CodexCredentialRefreshError> {
        self.execute_refresh(
            due.account.id().clone(),
            due.account.revision(),
            policy,
            "scheduled_refresh",
        )
        .await
    }

    /// 即时（401 被保留待刷新后）触发一次权威 RT；与定时路径共用租约内复查闭环
    pub async fn refresh_rejected_access_token(
        &self,
        account_id: ProviderAccountId,
        expected_revision: CredentialRevision,
    ) -> Result<CodexCredentialRefreshOutcome, CodexCredentialRefreshError> {
        let policy = self.runtime_policy.load_refresh_policy().await?;
        self.execute_refresh(
            account_id,
            expected_revision,
            policy,
            "rejected_access_token",
        )
        .await
    }

    /// 定时与即时两路共用的租约内最新行复查 + RT + 提交
    async fn execute_refresh(
        &self,
        account_id: ProviderAccountId,
        expected_revision: CredentialRevision,
        policy: ProviderRefreshPolicy,
        operation: &'static str,
    ) -> Result<CodexCredentialRefreshOutcome, CodexCredentialRefreshError> {
        let account_id_s = account_id.to_string();
        let capacity = self
            .leases
            .try_acquire(ProviderLeaseRequest::RefreshCapacity(
                ProviderRefreshCapacityRequest::new(policy.concurrency()),
            ))
            .await?;
        let _capacity_guard = match capacity {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Ok(CodexCredentialRefreshOutcome::LeaseUnavailable {
                    account_id: account_id_s,
                });
            }
        };
        let acquisition = self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(account_id.clone(), expected_revision),
            ))
            .await?;
        let _guard = match acquisition {
            ProviderLeaseAcquisition::Acquired(guard) => guard,
            ProviderLeaseAcquisition::Busy { .. } => {
                return Ok(CodexCredentialRefreshOutcome::LeaseUnavailable {
                    account_id: account_id_s,
                });
            }
        };
        // 获取租约后重读最新账号/凭据，避免使用取租约前的旧快照
        let loaded = self
            .repository
            .store()
            .load_current_credential(&account_id)
            .await
            .map_err(CodexCredentialRefreshError::Store)?;
        let fresh_account = &loaded.account;
        if fresh_account.revision() != expected_revision
            || state_rank(
                fresh_account.credential_state(),
                fresh_account.last_error_reason(),
            ) != 0
        {
            return Ok(CodexCredentialRefreshOutcome::Stale {
                account_id: account_id_s,
            });
        }
        let runtime = self.repository.decode_runtime_credential(&loaded)?;
        let Some(secret) = runtime.authentication.oauth().cloned() else {
            return Ok(CodexCredentialRefreshOutcome::Stale {
                account_id: account_id_s,
            });
        };
        let Some(refresh_token) = secret.refresh_token.clone() else {
            return Ok(CodexCredentialRefreshOutcome::Stale {
                account_id: account_id_s,
            });
        };
        let now = SystemTime::now();
        let recovery_window_exhausted =
            refresh_recovery_window_exhausted(fresh_account.access_token_expires_at(), now);
        if !recovery_window_exhausted {
            // 定时先取 Ready 快照、即时先写退避时，本轮直接跳过，避免重复发 RT
            if fresh_account
                .next_refresh_at()
                .is_some_and(|until| until > now)
            {
                return Ok(CodexCredentialRefreshOutcome::Transient {
                    account_id: account_id_s,
                });
            }
            let due_ok = fresh_account.last_error_reason()
                == Some(AccountErrorReason::AccessTokenExpired)
                || fresh_account
                    .access_token_expires_at()
                    .is_some_and(|expires| {
                        policy.is_refresh_due_staggered(fresh_account.id(), expires, now)
                    });
            if !due_ok {
                return Ok(CodexCredentialRefreshOutcome::Stale {
                    account_id: account_id_s,
                });
            }
        }
        let observed_at = SystemTime::now();
        let refresh_result = match refresh_stored_token(
            &self.repository,
            self.refresher.as_ref(),
            self.diagnostics.as_ref(),
            fresh_account,
            refresh_token.expose_secret(),
            operation,
        )
        .await
        {
            Ok(result) => result,
            Err(CredentialRepositoryError::RevisionConflict(_)) => {
                return Ok(CodexCredentialRefreshOutcome::Stale {
                    account_id: account_id_s,
                });
            }
            Err(error) => return Err(error.into()),
        };
        match refresh_result {
            Ok(tokens) => {
                let current_access_token = secret.access_token.clone();
                let has_new_at = tokens
                    .access_token
                    .as_deref()
                    .is_some_and(|value| value != current_access_token.expose_secret());
                let backoff_attempt = if has_new_at {
                    1
                } else {
                    self.credential_state
                        .record_refresh_backoff(&account_id, REFRESH_BACKOFF_WINDOW)
                        .await
                        .unwrap_or(1)
                };
                self.persist_success(fresh_account, secret, tokens, backoff_attempt)
                    .await
            }
            Err(RefreshFailure::InvalidGrant { message, upstream }) => {
                self.persist_terminal(
                    fresh_account,
                    CredentialState::Expired,
                    RefreshFailureContext::new(
                        observed_at,
                        "refresh_invalid_grant",
                        message,
                        upstream.as_deref(),
                    ),
                    CodexCredentialRefreshOutcome::Invalidated {
                        account_id: account_id_s,
                    },
                )
                .await
            }
            Err(RefreshFailure::Banned { message, upstream }) => {
                self.persist_terminal(
                    fresh_account,
                    CredentialState::Banned,
                    RefreshFailureContext::new(
                        observed_at,
                        "account_banned",
                        message,
                        upstream.as_deref(),
                    ),
                    CodexCredentialRefreshOutcome::Banned {
                        account_id: account_id_s,
                    },
                )
                .await
            }
            Err(failure) if recovery_window_exhausted => {
                self.persist_terminal(
                    fresh_account,
                    CredentialState::Expired,
                    RefreshFailureContext::new(
                        observed_at,
                        "refresh_recovery_window_exhausted",
                        failure.message().map(str::to_owned),
                        failure.upstream(),
                    ),
                    CodexCredentialRefreshOutcome::Invalidated {
                        account_id: account_id_s,
                    },
                )
                .await
            }
            Err(RefreshFailure::RetryableTransport { message, .. }) => {
                if self
                    .defer_refresh(fresh_account, "transport-not-sent", Some(&message), None)
                    .await?
                {
                    Ok(CodexCredentialRefreshOutcome::Transient {
                        account_id: account_id_s,
                    })
                } else {
                    Ok(CodexCredentialRefreshOutcome::Stale {
                        account_id: account_id_s,
                    })
                }
            }
            Err(RefreshFailure::Transport {
                message, upstream, ..
            }) => {
                if self
                    .defer_refresh(
                        fresh_account,
                        "transport-ambiguous",
                        message.as_deref(),
                        upstream.as_deref(),
                    )
                    .await?
                {
                    Ok(CodexCredentialRefreshOutcome::Transient {
                        account_id: account_id_s,
                    })
                } else {
                    Ok(CodexCredentialRefreshOutcome::Stale {
                        account_id: account_id_s,
                    })
                }
            }
        }
    }

    async fn list_due_refresh(
        &self,
        excluded: &BTreeSet<ProviderAccountId>,
        policy: ProviderRefreshPolicy,
    ) -> Result<
        (Vec<DueCodexCredential>, Vec<CodexCredentialRefreshOutcome>),
        CodexCredentialRefreshError,
    > {
        let now = SystemTime::now();
        let provider = ProviderKind::new(PROVIDER_NAME).map_err(|source| {
            CredentialRepositoryError::InvalidCredentialData(Some(ErrorSource::new(source)))
        })?;
        let limit = NonZeroU32::new(MAX_REFRESH_BATCH)
            .ok_or(CredentialRepositoryError::InvalidCredentialData(None))?;
        // 查询窗口按错峰上界（2×margin）放宽，先取回候选超集，
        // 再在内存中按账号稳定偏移收窄；存储层谓词保持通用窗口语义。
        let query = ProviderRefreshQuery::new(
            provider,
            now.checked_add(policy.staggered_refresh_bound())
                .unwrap_or(now),
            now.checked_sub(REFRESH_RECOVERY_WINDOW)
                .unwrap_or(SystemTime::UNIX_EPOCH),
            now,
            excluded.iter().cloned().collect(),
            limit,
        );
        let candidates = self.repository.list_refresh_candidates(query).await?;
        let mut due = Vec::with_capacity(candidates.len());
        let mut failures = Vec::new();
        for loaded in candidates {
            // 按账号稳定错峰偏移收窄到本轮真正到期的账号，避免同批到期账号
            // 同一轮齐刷；已过期账号 remaining 为负、偏移判定恒真，恢复窗口
            // 的强制刷新不受错峰影响。无到期时间的账号不会成为候选。
            if !loaded
                .account
                .access_token_expires_at()
                .is_some_and(|expires_at| {
                    policy.is_refresh_due_staggered(loaded.account.id(), expires_at, now)
                })
            {
                continue;
            }
            let account_id = loaded.account.id().to_string();
            match self.repository.decode_runtime_credential(&loaded) {
                Ok(runtime)
                    if runtime
                        .authentication
                        .oauth()
                        .is_some_and(|secret| secret.refresh_token.is_some()) =>
                {
                    let Some(secret) = runtime.authentication.oauth() else {
                        unreachable!("OAuth runtime authentication was checked above")
                    };
                    due.push(DueCodexCredential {
                        account: loaded.account,
                        secret: secret.clone(),
                    });
                }
                Ok(_) | Err(_) => {
                    failures.push(CodexCredentialRefreshOutcome::Failed { account_id });
                }
            }
        }
        Ok((due, failures))
    }

    async fn persist_success(
        &self,
        account: &ProviderAccount,
        current_secret: CodexOAuthSecret,
        tokens: TokenPair,
        backoff_attempt: u32,
    ) -> Result<CodexCredentialRefreshOutcome, CodexCredentialRefreshError> {
        let native_refresh_plan = verified_refresh_plan(account, &current_secret, &tokens);
        record_oauth_recovery(
            CodexOAuthRecoveryOperation::ScheduledRefresh,
            Some(account.id().as_str()),
            tokens
                .access_token
                .as_deref()
                .unwrap_or_else(|| current_secret.access_token.expose_secret()),
            tokens.refresh_token.as_deref().or_else(|| {
                current_secret
                    .refresh_token
                    .as_ref()
                    .map(ExposeSecret::expose_secret)
            }),
        );
        let outcome = self
            .repository
            .commit_automatic_oauth_refresh(account, tokens, native_refresh_plan, backoff_attempt)
            .await
            .map_err(CodexCredentialRefreshError::from);
        match outcome {
            Ok(AutomaticRefreshOutcome::Refreshed { new_revision }) => {
                let _ = self
                    .credential_state
                    .clear_refresh_backoff(account.id())
                    .await;
                tracing::info!(
                    account_id = %account.id(),
                    credential_revision = new_revision.get(),
                    "OpenAI OAuth refresh succeeded"
                );
                Ok(CodexCredentialRefreshOutcome::Refreshed {
                    account_id: account.id().to_string(),
                    credential_revision: new_revision.get(),
                })
            }
            Ok(AutomaticRefreshOutcome::WindowExhausted)
            | Ok(AutomaticRefreshOutcome::Deferred)
            | Ok(AutomaticRefreshOutcome::Stale) => Ok(CodexCredentialRefreshOutcome::Stale {
                account_id: account.id().to_string(),
            }),
            Err(error) => Err(error),
        }
    }

    async fn persist_terminal(
        &self,
        account: &ProviderAccount,
        credential_state: CredentialState,
        failure: RefreshFailureContext<'_>,
        outcome: CodexCredentialRefreshOutcome,
    ) -> Result<CodexCredentialRefreshOutcome, CodexCredentialRefreshError> {
        let RefreshFailureContext {
            observed_at,
            reason,
            message,
            upstream,
        } = failure;
        // 用 RT 请求开始时间和凭据版本原子写入，避免额度观测使同一 RT 的永久拒绝丢失
        match self
            .repository
            .apply_terminal_refresh_state(
                account,
                credential_state,
                observed_at,
                message.as_deref(),
            )
            .await
        {
            Ok(()) => {
                tracing::warn!(
                    account_id = %account.id(),
                    ?credential_state,
                    reason,

                    upstream_status = ?upstream.map(RefreshUpstreamFailure::status),



                    access_token_expires_at = ?account.access_token_expires_at()
                        .map(DateTime::<Utc>::from),
                    recovery_deadline = ?refresh_recovery_deadline(account.access_token_expires_at())
                        .map(DateTime::<Utc>::from),
                    "OpenAI OAuth refresh marked account terminal"
                );
                Ok(outcome)
            }
            Err(CredentialRepositoryError::RevisionConflict(_)) => {
                Ok(CodexCredentialRefreshOutcome::Stale {
                    account_id: account.id().to_string(),
                })
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn defer_refresh(
        &self,
        account: &ProviderAccount,
        reason: &'static str,
        upstream_message: Option<&str>,
        upstream: Option<&RefreshUpstreamFailure>,
    ) -> Result<bool, CodexCredentialRefreshError> {
        let attempt = self
            .credential_state
            .record_refresh_backoff(account.id(), REFRESH_BACKOFF_WINDOW)
            .await
            .unwrap_or(1);
        let retry_at = oauth_refresh_retry_at(
            account.id(),
            account.access_token_expires_at(),
            SystemTime::now(),
            attempt,
            reason,
        )?;
        let message = upstream_message
            .filter(|message| !message.trim().is_empty())
            .map(str::to_owned);
        let error_reason = upstream.map(|_| {
            account
                .credential_state()
                .error_reason()
                .unwrap_or(AccountErrorReason::AccessTokenExpired)
        });
        match self
            .repository
            .defer_account_refresh(account, retry_at, error_reason, message)
            .await
        {
            Ok(true) => {
                log_refresh_deferred(
                    account.id(),
                    account.access_token_expires_at(),
                    attempt,
                    reason,
                    upstream,
                    retry_at,
                );
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(CredentialRepositoryError::RevisionConflict(_)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}
