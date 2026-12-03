use super::*;
use gateway_core::account::CredentialRevision;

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
            assert_eq!(slot.last_probe_finished_at, Some(finished_at));
        }
    }
    let mut banned = ScheduledRecheck::new(&candidate(AccountErrorReason::AccountBanned, now), now);
    let six_hours = Duration::from_secs(6 * 3600);
    assert_eq!(banned.due_at, now + six_hours);
    let finished_at = banned.due_at;
    banned.postpone(finished_at);
    assert_eq!(banned.due_at, finished_at + six_hours);
}

#[test]
fn reported_h3_model_is_used_only_for_the_h3_class() {
    let mut item = candidate(AccountErrorReason::UpstreamNotFound, SystemTime::UNIX_EPOCH);
    item.message = Some(
        "Google 404 NOT_FOUND (models/gemini-example): Requested entity was not found.".into(),
    );
    assert_eq!(
        recorded_model(&item).unwrap().as_str(),
        "models/gemini-example"
    );
    item.reason = AccountErrorReason::AccountUnverified;
    assert_eq!(recorded_model(&item), None);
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
