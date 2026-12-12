//! Process-local evidence for generation 404s.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use gateway_core::account::ProviderAccountId;
use sha2::{Digest, Sha256};

const WINDOW: Duration = Duration::from_secs(10 * 60);
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);
const MAX_MODELS: usize = 1024;
const MAX_ACCOUNTS_PER_MODEL: usize = 128;

static NEXT_SEND_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_send_seq() -> u64 {
    NEXT_SEND_SEQ.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
pub(crate) struct HealthEvidence {
    models: BTreeMap<[u8; 32], ModelEvidence>,
    next_prune_at: Option<Instant>,
}

struct ModelEvidence {
    last_activity: Instant,
    last_success: Option<(Instant, u64)>,
    strikes: BTreeMap<ProviderAccountId, (Instant, u64)>,
}

impl ModelEvidence {
    fn prune_strikes(&mut self, now: Instant) {
        self.strikes
            .retain(|_, (last, _)| now.duration_since(*last) < WINDOW);
        if self
            .last_success
            .is_some_and(|(at, _)| now.duration_since(at) >= WINDOW)
        {
            self.last_success = None;
        }
    }
}

impl HealthEvidence {
    pub(crate) fn success(
        &mut self,
        model: &str,
        account: &ProviderAccountId,
        send_seq: u64,
        now: Instant,
    ) {
        let evidence = self.model(model, now);
        evidence.prune_strikes(now);
        if evidence
            .strikes
            .get(account)
            .is_some_and(|&(_, strike_seq)| send_seq > strike_seq)
        {
            evidence.strikes.remove(account);
        }
        if evidence
            .last_success
            .is_none_or(|(_, prev_seq)| send_seq > prev_seq)
        {
            evidence.last_success = Some((now, send_seq));
        }
    }

    pub(crate) fn strike(
        &mut self,
        model: &str,
        account: &ProviderAccountId,
        send_seq: u64,
        now: Instant,
    ) -> bool {
        let model = self.model(model, now);
        model.prune_strikes(now);
        if model.strikes.len() >= MAX_ACCOUNTS_PER_MODEL
            && !model.strikes.contains_key(account)
            && let Some((oldest, _)) = model.strikes.iter().min_by_key(|(_, (last, _))| *last)
        {
            let oldest = oldest.clone();
            model.strikes.remove(&oldest);
        }
        // Stamp causal order by when the upstream request was sent, so late 200s from
        // requests sent before a model removal cannot clear strikes sent after it.
        let prev = model.strikes.get(account).copied();
        let confirmed = prev.is_some();
        let effective_seq = prev.map_or(send_seq, |(_, prev_seq)| prev_seq.max(send_seq));
        model.strikes.insert(account.clone(), (now, effective_seq));
        let post_success_accounts = model
            .strikes
            .values()
            .filter(|&&(_, strike_seq)| {
                model
                    .last_success
                    .is_none_or(|(_, success_seq)| strike_seq > success_seq)
            })
            .count();
        confirmed && post_success_accounts < 2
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
