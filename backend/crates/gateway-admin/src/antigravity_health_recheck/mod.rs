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

use crate::{
    model::{
        AdminError,
        accounts::{
            AccountConnectionTestEvent, AccountConnectionTestEventStream,
            AntigravityHealthRecheckCandidate,
        },
    },
    ports::store::AccountStore,
    use_case::accounts::AccountsService,
};

const TICK: Duration = Duration::from_secs(30);
const LEASE_TTL: Duration = Duration::from_secs(180);

pub(crate) struct AntigravityHealthRecheckTask {
    accounts: Arc<dyn AccountsService>,
    store: Arc<dyn AccountStore>,
    started_at: SystemTime,
    schedule: Mutex<BTreeMap<ProviderAccountId, ScheduledRecheck>>,
}

#[derive(Clone, Copy)]
struct ScheduledRecheck {
    reason: AccountErrorReason,
    due_at: SystemTime,
    attempt: usize,
    last_probe_finished_at: Option<SystemTime>,
}

impl ScheduledRecheck {
    fn new(candidate: &AntigravityHealthRecheckCandidate, started_at: SystemTime) -> Self {
        let since = if candidate.reason == AccountErrorReason::AccountBanned {
            candidate.marked_at
        } else {
            candidate.marked_at.max(started_at)
        };
        Self {
            reason: candidate.reason,
            due_at: since + probe_delay(candidate.reason, 0),
            attempt: 0,
            last_probe_finished_at: None,
        }
    }

    fn postpone(&mut self, now: SystemTime) {
        self.attempt = self.attempt.saturating_add(1);
        self.due_at = now + probe_delay(self.reason, self.attempt);
        self.last_probe_finished_at = Some(now);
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
    pub(crate) fn new(accounts: Arc<dyn AccountsService>, store: Arc<dyn AccountStore>) -> Self {
        Self {
            accounts,
            store,
            started_at: SystemTime::now(),
            schedule: Mutex::new(BTreeMap::new()),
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

    fn due_candidates(
        &self,
        candidates: Vec<AntigravityHealthRecheckCandidate>,
        now: SystemTime,
    ) -> Vec<AntigravityHealthRecheckCandidate> {
        let mut schedule = self.schedule.lock().unwrap_or_else(|err| err.into_inner());
        let active: BTreeSet<_> = candidates
            .iter()
            .map(|candidate| &candidate.account_id)
            .collect();
        schedule.retain(|id, _| active.contains(id));
        let mut due = candidates
            .into_iter()
            .filter_map(|candidate| {
                let slot = schedule
                    .entry(candidate.account_id.clone())
                    .or_insert_with(|| ScheduledRecheck::new(&candidate, self.started_at));
                if slot.reason != candidate.reason
                    || slot
                        .last_probe_finished_at
                        .is_none_or(|at| candidate.marked_at > at)
                {
                    *slot = ScheduledRecheck::new(&candidate, self.started_at);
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

    async fn probe(&self, candidate: &AntigravityHealthRecheckCandidate) -> bool {
        let Ok(Some(account)) = self.store.load_account_record(&candidate.account_id).await else {
            return false;
        };
        if !account.enabled
            || account.provider_kind.as_str() != "antigravity"
            || account.authentication_kind != "oauth"
            || account.credential_revision.get() != candidate.revision.get()
            || account.last_error_reason != Some(candidate.reason)
            || candidate.reason.antigravity_health_state() != Some(account.credential_state)
        {
            return false;
        }
        let model = match recorded_model(candidate) {
            Some(model) => model,
            None => {
                let Ok(models) = self.accounts.models(&candidate.account_id, false).await else {
                    return false;
                };
                let Some(model) = models.models.into_iter().next() else {
                    return false;
                };
                model.id
            }
        };
        let started_at = SystemTime::now();
        let Ok(events) = self
            .accounts
            .test_connection(
                AccountProbeTarget::AntigravityHealthRecheck(candidate.account_id.clone()),
                model,
            )
            .await
        else {
            return false;
        };
        if !drain_probe(events).await {
            return false;
        }
        // The provider normally clears before reporting completion. The shared CAS also covers
        // a failed first write, and refuses a newer observation or any different class.
        match self
            .store
            .clear_antigravity_health_after_probe(candidate, started_at)
            .await
        {
            Ok(_) => true,
            Err(_) => {
                tracing::warn!(
                    account_id = candidate.account_id.as_str(),
                    class = candidate.reason.as_str(),
                    "Antigravity recheck could not clear account health"
                );
                false
            }
        }
    }

    fn record_probe(
        &self,
        candidate: &AntigravityHealthRecheckCandidate,
        succeeded: bool,
        now: SystemTime,
    ) {
        let mut schedule = self.schedule.lock().unwrap_or_else(|err| err.into_inner());
        if succeeded {
            schedule.remove(&candidate.account_id);
        } else if let Some(slot) = schedule.get_mut(&candidate.account_id) {
            slot.postpone(now);
        }
    }
}

impl ScheduledTask for AntigravityHealthRecheckTask {
    fn run_cycle(
        &self,
        context: WorkerCycleContext,
    ) -> futures::future::BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            if context.cancellation().is_cancelled() {
                return Ok(());
            }
            let candidates = self
                .store
                .antigravity_health_recheck_candidates()
                .await
                .map_err(|_| WorkerTaskError::safe("Could not read Antigravity health rechecks"))?;
            for candidate in self.due_candidates(candidates, SystemTime::now()) {
                let succeeded = tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => break,
                    result = tokio::time::timeout(TICK, self.probe(&candidate)) => result.unwrap_or(false),
                };
                self.record_probe(&candidate, succeeded, SystemTime::now());
            }
            Ok(())
        })
    }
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

async fn drain_probe(mut events: AccountConnectionTestEventStream) -> bool {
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

#[cfg(test)]
mod tests;
