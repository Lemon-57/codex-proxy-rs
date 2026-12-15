//! 验证 Antigravity 健康复查的计划与探测结果

#[path = "../src/antigravity_health_recheck.rs"]
#[allow(dead_code)]
mod implementation;
use gateway_admin::model::accounts::{
    AccountConnectionTestEvent, AntigravityHealthRecheckCandidate,
};
use gateway_core::{
    account::{AccountErrorReason, CredentialRevision, ProviderAccountId},
    routing::UpstreamModelId,
};
use implementation::*;
use std::time::{Duration, SystemTime};

fn candidate(
    reason: AccountErrorReason,
    marked_at: SystemTime,
) -> AntigravityHealthRecheckCandidate {
    AntigravityHealthRecheckCandidate {
        account_id: ProviderAccountId::new("acct_health").unwrap(),
        revision: CredentialRevision::new(1).unwrap(),
        reason,
        message: None,
        marked_at,
    }
}

#[test]
fn initial_delay_and_failed_probe_backoff_follow_the_health_class() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
    for reason in [
        AccountErrorReason::AccountUnverified,
        AccountErrorReason::UpstreamNotFound,
    ] {
        let marked_at = now - Duration::from_secs(500);
        let mut slot = ScheduledRecheck::new(&candidate(reason, marked_at), now);
        assert_eq!(slot.due_at.duration_since(now).unwrap().as_secs(), 5 * 60);
        for minutes in [10, 20, 40, 60, 60] {
            let finished_at = slot.due_at + Duration::from_secs(2);
            slot.postpone(finished_at);
            assert_eq!(
                slot.due_at.duration_since(finished_at).unwrap().as_secs(),
                minutes * 60
            );
        }
    }
    let marked_at = now - Duration::from_secs(3600);
    let mut banned = ScheduledRecheck::new(
        &candidate(AccountErrorReason::AccountBanned, marked_at),
        now,
    );
    let six_hours = Duration::from_secs(6 * 3600);
    assert_eq!(banned.due_at, now + six_hours);
    let finished_at = banned.due_at;
    banned.postpone(finished_at);
    assert_eq!(banned.due_at, finished_at + six_hours);
}

#[test]
fn reported_h3_model_is_used_only_for_the_h3_class() {
    use gateway_admin::model::provider_credentials::ProviderModel;
    let mut item = candidate(AccountErrorReason::UpstreamNotFound, SystemTime::UNIX_EPOCH);
    item.message = Some(
        "Google 404 NOT_FOUND (models/gemini-example): Requested entity was not found.".into(),
    );
    let model = |id: &str| ProviderModel {
        daybreak: Vec::new(),
        id: UpstreamModelId::new(id).unwrap(),
        name: id.to_owned(),
    };
    let fallback = model("models/gemini-first");
    let recorded = model("models/gemini-example");
    let catalog = [fallback.clone(), recorded.clone()];
    assert_eq!(recheck_model(&item, &catalog), Some(recorded.id));
    assert_eq!(
        recheck_model(&item, std::slice::from_ref(&fallback)),
        Some(fallback.id.clone())
    );
    assert_eq!(recheck_model(&item, &[]), None);
    item.reason = AccountErrorReason::AccountUnverified;
    assert_eq!(recheck_model(&item, &catalog), Some(fallback.id));
}

#[test]
fn cycle_orders_probes_limits_work_and_keeps_skipped_attempts() {
    let first_cycle = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
    let mut schedule = RecheckSchedule::default();
    assert_eq!(schedule.begin_cycle(first_cycle), first_cycle);
    let make = |id: &str, secs| {
        let mut account = candidate(
            AccountErrorReason::UpstreamNotFound,
            first_cycle + Duration::from_secs(secs),
        );
        account.account_id = ProviderAccountId::new(id).unwrap();
        account
    };
    let first = make("acct_z", 0);
    let second = make("acct_y", 10);
    let third = make("acct_x", 20);
    let candidates = vec![third.clone(), second.clone(), first.clone()];
    let now = first_cycle + Duration::from_secs(330);
    assert_eq!(schedule.begin_cycle(now), first_cycle);
    let due = schedule.due_candidates(candidates.clone(), first_cycle, now);
    assert_eq!(
        due.iter()
            .map(|item| item.account_id.as_str())
            .collect::<Vec<_>>(),
        ["acct_z", "acct_y"]
    );
    schedule.record_probe(&first, ProbeOutcome::Skipped, now);
    schedule.record_probe(&second, ProbeOutcome::Failed, now);
    assert_eq!(schedule.entries[&first.account_id].attempt, 0);
    assert_eq!(schedule.entries[&second.account_id].attempt, 1);
    let next = schedule.due_candidates(candidates, first_cycle, now + TICK);
    assert_eq!(
        next.iter()
            .map(|item| item.account_id.as_str())
            .collect::<Vec<_>>(),
        ["acct_x", "acct_z"]
    );
    schedule.record_probe(&third, ProbeOutcome::Succeeded, now + TICK);
    assert!(!schedule.entries.contains_key(&third.account_id));
}

#[test]
fn changed_class_and_new_mark_restart_the_delay() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
    let mut schedule = RecheckSchedule::default();
    let first_cycle = schedule.begin_cycle(now);
    let mut item = candidate(AccountErrorReason::AccountUnverified, now);
    let due = now + Duration::from_secs(300);
    assert_eq!(
        schedule
            .due_candidates(vec![item.clone()], first_cycle, due)
            .len(),
        1
    );
    schedule.record_probe(&item, ProbeOutcome::Failed, due);
    item.marked_at = due + Duration::from_secs(3);
    assert!(
        schedule
            .due_candidates(vec![item.clone()], first_cycle, item.marked_at)
            .is_empty()
    );
    assert_eq!(schedule.entries[&item.account_id].attempt, 0);
    assert_eq!(
        schedule.entries[&item.account_id].due_at,
        item.marked_at + Duration::from_secs(300)
    );
    item.reason = AccountErrorReason::AccountBanned;
    assert!(
        schedule
            .due_candidates(vec![item.clone()], first_cycle, item.marked_at)
            .is_empty()
    );
    assert_eq!(
        schedule.entries[&item.account_id].due_at,
        item.marked_at + Duration::from_secs(6 * 3600)
    );
}

#[tokio::test]
async fn probe_requires_a_completion_event() {
    assert!(!drain_probe(Box::pin(futures::stream::empty())).await);
    assert!(
        drain_probe(Box::pin(futures::stream::iter([
            AccountConnectionTestEvent::Completed
        ])))
        .await
    );
}
