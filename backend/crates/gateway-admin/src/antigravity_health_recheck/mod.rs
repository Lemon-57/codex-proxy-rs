//! Scheduled generation probes for Antigravity OAuth accounts with upstream health failures.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use futures::StreamExt as _;
use gateway_core::{
    account::{AccountErrorReason, ProviderAccountId},
    engine::probe::AccountProbeTarget,
    routing::UpstreamModelId,
    task::{
        ScheduledTask, WorkerContribution, WorkerCycleContext, WorkerId, WorkerKind,
        WorkerLeaseRequest, WorkerRegistration, WorkerRunnable, WorkerSchedule, WorkerTaskError,
    },
};

use crate::antigravity_recheck_dependencies::{
    AccountsService,
    model::{
        AdminError, AdminErrorKind,
        accounts::{
            AccountConnectionTestEvent, AccountConnectionTestEventStream,
            AntigravityHealthRecheckCandidate,
        },
    },
    ports::store::{AccountStore, SettingsStore},
};

pub(crate) const TICK: Duration = Duration::from_secs(30);
const LEASE_TTL: Duration = Duration::from_secs(180);

pub(crate) struct AntigravityHealthRecheckTask {
    accounts: Arc<dyn AccountsService>,
    store: Arc<dyn AccountStore>,
    settings: Arc<dyn SettingsStore>,
    schedule: Mutex<RecheckSchedule>,
}

#[derive(Default)]
pub(crate) struct RecheckSchedule {
    first_cycle_ran_at: Option<SystemTime>,
    pub(crate) entries: BTreeMap<ProviderAccountId, ScheduledRecheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Clone, Copy)]
pub(crate) struct ScheduledRecheck {
    reason: AccountErrorReason,
    marked_at: SystemTime,
    pub(crate) due_at: SystemTime,
    pub(crate) attempt: usize,
}

impl ScheduledRecheck {
    pub(crate) fn new(
        candidate: &AntigravityHealthRecheckCandidate,
        first_cycle_ran_at: SystemTime,
    ) -> Self {
        let since = candidate.marked_at.max(first_cycle_ran_at);
        Self {
            reason: candidate.reason,
            marked_at: candidate.marked_at,
            due_at: since + probe_delay(candidate.reason, 0),
            attempt: 0,
        }
    }

    pub(crate) fn postpone(&mut self, now: SystemTime) {
        self.attempt = self.attempt.saturating_add(1);
        self.due_at = now + probe_delay(self.reason, self.attempt);
    }
}

fn probe_delay(reason: AccountErrorReason, attempt: usize) -> Duration {
    let minutes = if reason == AccountErrorReason::AccountBanned {
        360
    } else {
        [5, 10, 20, 40].get(attempt).copied().unwrap_or(60)
    };
    Duration::from_secs(minutes * 60)
}

impl AntigravityHealthRecheckTask {
    pub(crate) fn new(
        accounts: Arc<dyn AccountsService>,
        store: Arc<dyn AccountStore>,
        settings: Arc<dyn SettingsStore>,
    ) -> Self {
        Self {
            accounts,
            store,
            settings,
            schedule: Mutex::new(RecheckSchedule::default()),
        }
    }

    pub(crate) fn into_worker(self) -> Result<WorkerContribution, AdminError> {
        let id = WorkerId::try_new(WorkerKind::AntigravityHealthRecheck, "admin")
            .map_err(|_| AdminError::internal("Invalid Antigravity health recheck worker ID"))?;
        let schedule = WorkerSchedule::try_new(
            TICK,
            Duration::from_secs(5),
            Duration::from_secs(60),
            LEASE_TTL,
            TICK,
        )
        .map_err(|_| AdminError::internal("Invalid Antigravity health recheck schedule"))?;
        let lease = WorkerLeaseRequest::try_new(id.clone(), LEASE_TTL)
            .map_err(|_| AdminError::internal("Invalid Antigravity health recheck lease"))?;
        let registration = WorkerRegistration::try_new(
            id,
            WorkerRunnable::Scheduled {
                schedule,
                lease: Some(lease),
                task: Box::new(self),
            },
        )
        .map_err(|_| AdminError::internal("Antigravity health recheck registration failed"))?;
        Ok(WorkerContribution::Registration(registration))
    }

    /// 复检会向上游发起生成请求，按 Antigravity 账号查询设置决定是否运行
    /// 零主动探测或设置无法确认时本轮不探测，管理员仍可手动验证账号
    async fn background_probes_enabled(&self) -> bool {
        let Ok(settings) = self.settings.load_runtime_settings().await else {
            return false;
        };
        settings
            .values
            .provider_settings
            .iter()
            .find(|(kind, _)| kind.as_str() == "antigravity")
            .is_none_or(|(_, settings)| {
                match settings.expose_to_provider().get("backgroundRefresh") {
                    None => true,
                    Some(value) => value.as_bool().unwrap_or(false),
                }
            })
    }

    async fn candidate_is_current(&self, candidate: &AntigravityHealthRecheckCandidate) -> bool {
        let Ok(Some(account)) = self.store.load_account_record(&candidate.account_id).await else {
            return false;
        };
        account.enabled
            && account.provider_kind.as_str() == "antigravity"
            && account.authentication_kind == "oauth"
            && account.credential_revision.get() == candidate.revision.get()
            && account.last_error_reason == Some(candidate.reason)
            && candidate.reason.antigravity_health_state() == Some(account.credential_state)
            && SystemTime::from(account.credential_observed_at) == candidate.marked_at
    }

    async fn probe(&self, candidate: &AntigravityHealthRecheckCandidate) -> ProbeOutcome {
        let deadline = tokio::time::Instant::now() + TICK;
        let Ok(Some(model)) = tokio::time::timeout_at(deadline, async {
            if !self.candidate_is_current(candidate).await {
                return None;
            }
            // 普通读取不为失效或封禁账号查询上游，复检显式实时读取目录
            let catalog = self
                .accounts
                .models(&candidate.account_id, true)
                .await
                .ok()?;
            let model = recheck_model(candidate, &catalog.models)?;
            self.candidate_is_current(candidate).await.then_some(model)
        })
        .await
        else {
            return ProbeOutcome::Skipped;
        };
        let started_at = SystemTime::now();
        let completed = tokio::time::timeout_at(deadline, async {
            let events = self
                .accounts
                .test_connection(
                    AccountProbeTarget::AntigravityHealthRecheck(candidate.account_id.clone()),
                    model,
                )
                .await?;
            Ok::<_, AdminError>(drain_probe(events).await)
        })
        .await;
        match completed {
            Ok(Ok(true)) => {}
            Ok(Err(error)) if error.kind() == AdminErrorKind::NotFound => {
                return ProbeOutcome::Skipped;
            }
            _ => {
                return match tokio::time::timeout_at(deadline, self.candidate_is_current(candidate))
                    .await
                {
                    Ok(false) => ProbeOutcome::Skipped,
                    _ => ProbeOutcome::Failed,
                };
            }
        }
        // The shared CAS also covers a pending or failed clear from the provider's background task.
        let clear_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(2));
        if !matches!(
            tokio::time::timeout_at(
                clear_deadline,
                self.store
                    .clear_antigravity_health_after_probe(candidate, started_at),
            )
            .await,
            Ok(Ok(_))
        ) {
            tracing::warn!(
                account_id = candidate.account_id.as_str(),
                class = candidate.reason.as_str(),
                "Antigravity recheck could not clear account health"
            );
        }
        ProbeOutcome::Succeeded
    }
}

impl RecheckSchedule {
    pub(crate) fn begin_cycle(&mut self, now: SystemTime) -> SystemTime {
        *self.first_cycle_ran_at.get_or_insert(now)
    }

    pub(crate) fn due_candidates(
        &mut self,
        candidates: Vec<AntigravityHealthRecheckCandidate>,
        first_cycle_ran_at: SystemTime,
        now: SystemTime,
    ) -> Vec<AntigravityHealthRecheckCandidate> {
        let active: BTreeSet<_> = candidates
            .iter()
            .map(|candidate| &candidate.account_id)
            .collect();
        self.entries.retain(|id, _| active.contains(id));
        let mut due = candidates
            .into_iter()
            .filter_map(|candidate| {
                let slot = self
                    .entries
                    .entry(candidate.account_id.clone())
                    .or_insert_with(|| ScheduledRecheck::new(&candidate, first_cycle_ran_at));
                if slot.reason != candidate.reason || slot.marked_at != candidate.marked_at {
                    *slot = ScheduledRecheck::new(&candidate, first_cycle_ran_at);
                }
                (slot.due_at <= now).then_some((slot.due_at, candidate))
            })
            .collect::<Vec<_>>();
        due.sort_unstable_by(|(left_at, left), (right_at, right)| {
            (left_at, &left.account_id).cmp(&(right_at, &right.account_id))
        });
        due.into_iter()
            .take(2)
            .map(|(_, candidate)| candidate)
            .collect()
    }

    pub(crate) fn record_probe(
        &mut self,
        candidate: &AntigravityHealthRecheckCandidate,
        outcome: ProbeOutcome,
        now: SystemTime,
    ) {
        match outcome {
            ProbeOutcome::Succeeded => {
                self.entries.remove(&candidate.account_id);
            }
            ProbeOutcome::Failed => {
                if let Some(slot) = self.entries.get_mut(&candidate.account_id) {
                    slot.postpone(now);
                }
            }
            ProbeOutcome::Skipped => {
                if let Some(slot) = self.entries.get_mut(&candidate.account_id) {
                    slot.due_at = now + TICK;
                }
            }
        }
    }
}

impl ScheduledTask for AntigravityHealthRecheckTask {
    fn run_cycle(
        &self,
        context: WorkerCycleContext,
    ) -> futures::future::BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            if context.cancellation().is_cancelled() || !self.background_probes_enabled().await {
                return Ok(());
            }
            let first_cycle_ran_at = self
                .schedule
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .begin_cycle(SystemTime::now());
            let candidates = self
                .store
                .antigravity_health_recheck_candidates()
                .await
                .map_err(|_| WorkerTaskError::safe("Could not read Antigravity health rechecks"))?;
            let due = self
                .schedule
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .due_candidates(candidates, first_cycle_ran_at, SystemTime::now());
            for candidate in due {
                let outcome = tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => break,
                    outcome = self.probe(&candidate) => outcome,
                };
                self.schedule
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .record_probe(&candidate, outcome, SystemTime::now());
            }
            Ok(())
        })
    }
}

pub(crate) fn recheck_model(
    candidate: &AntigravityHealthRecheckCandidate,
    catalog: &[crate::antigravity_recheck_dependencies::model::provider_credentials::ProviderModel],
) -> Option<UpstreamModelId> {
    recorded_model(candidate)
        .filter(|recorded| catalog.iter().any(|model| &model.id == recorded))
        .or_else(|| catalog.first().map(|model| model.id.clone()))
}

fn recorded_model(candidate: &AntigravityHealthRecheckCandidate) -> Option<UpstreamModelId> {
    if candidate.reason != AccountErrorReason::UpstreamNotFound {
        return None;
    }
    let model = candidate
        .message
        .as_deref()?
        .strip_prefix("Google 404 NOT_FOUND (")?
        .strip_suffix("): Requested entity was not found.")?;
    UpstreamModelId::new(model.to_owned()).ok()
}

pub(crate) async fn drain_probe(mut events: AccountConnectionTestEventStream) -> bool {
    let mut completed = false;
    while let Some(event) = events.next().await {
        match event {
            AccountConnectionTestEvent::Completed => completed = true,
            AccountConnectionTestEvent::Failed { .. } => return false,
            _ => {}
        }
    }
    completed
}
