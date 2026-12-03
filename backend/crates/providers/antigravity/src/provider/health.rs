//! Process-local evidence for generation 404s.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use gateway_core::account::ProviderAccountId;
use sha2::{Digest, Sha256};

const WINDOW: Duration = Duration::from_secs(10 * 60);
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);
const MAX_MODELS: usize = 1024;
const MAX_ACCOUNTS_PER_MODEL: usize = 128;

#[derive(Default)]
pub(super) struct HealthEvidence {
    models: BTreeMap<[u8; 32], ModelEvidence>,
    next_prune_at: Option<Instant>,
}

struct ModelEvidence {
    last_activity: Instant,
    last_success: Option<Instant>,
    strikes: BTreeMap<ProviderAccountId, Instant>,
}

impl ModelEvidence {
    fn prune_strikes(&mut self, now: Instant) {
        self.strikes
            .retain(|_, last| now.duration_since(*last) < WINDOW);
    }
}

impl HealthEvidence {
    pub(super) fn success(&mut self, model: &str, now: Instant) {
        self.model(model, now).last_success = Some(now);
    }

    pub(super) fn strike(
        &mut self,
        model: &str,
        account: &ProviderAccountId,
        now: Instant,
    ) -> bool {
        let model = self.model(model, now);
        model.prune_strikes(now);
        if model.strikes.len() >= MAX_ACCOUNTS_PER_MODEL
            && !model.strikes.contains_key(account)
            && let Some((oldest, _)) = model.strikes.iter().min_by_key(|(_, last)| *last)
        {
            let oldest = oldest.clone();
            model.strikes.remove(&oldest);
        }
        // Only the most recent strike is needed to confirm the next one.
        let confirmed = model.strikes.insert(account.clone(), now).is_some();
        let recent_success = model
            .last_success
            .is_some_and(|success| now.duration_since(success) < WINDOW);
        confirmed && (model.strikes.len() < 2 || recent_success)
    }

    fn model(&mut self, model: &str, now: Instant) -> &mut ModelEvidence {
        // Unmapped client model names can be longer than internal model identifiers.
        let key: [u8; 32] = Sha256::digest(model.as_bytes()).into();
        if self.next_prune_at.is_none_or(|due| now >= due) {
            self.models.retain(|_, evidence| {
                evidence.prune_strikes(now);
                now.duration_since(evidence.last_activity) < WINDOW
            });
            self.next_prune_at = Some(now + PRUNE_INTERVAL);
        }
        if self.models.len() >= MAX_MODELS
            && !self.models.contains_key(&key)
            && let Some((oldest, _)) = self.models.iter().min_by_key(|(_, m)| m.last_activity)
        {
            let oldest = *oldest;
            self.models.remove(&oldest);
        }
        let evidence = self.models.entry(key).or_insert_with(|| ModelEvidence {
            last_activity: now,
            last_success: None,
            strikes: BTreeMap::new(),
        });
        evidence.last_activity = now;
        evidence
    }
}
