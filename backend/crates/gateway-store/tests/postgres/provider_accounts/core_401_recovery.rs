//! 401 恢复闭环与自动 RT 行锁提交的真实 PostgreSQL 并发/交错场景
use super::*;
use chrono::{DateTime, Utc};
use gateway_core::account::{
    AutomaticRefreshCommit, AutomaticRefreshOutcome, DeferAccountRefresh, OAuthAccessTokenRejected,
    OAuthAccessTokenRejectedOutcome, UpstreamConnection,
};
use sqlx::Row as _;

fn connection(id: &str, revision: u64) -> UpstreamConnection {
    UpstreamConnection::new(
        ProviderAccountId::new(id).expect("account id"),
        CredentialRevision::new(revision).expect("revision"),
        None,
    )
}

async fn seed_recoverable(repo: &PgProviderAccountRepository, id: &str) {
    let mut fixture = account(id, &format!("user-{id}"));
    fixture.has_refresh_token = true;
    fixture.access_token_expires_at = Some(Utc::now() + TimeDelta::hours(1));
    repo.insert_provider_account(fixture)
        .await
        .expect("seed recoverable account");
}

struct StateRow {
    state: String,
    reason: Option<String>,
    revision: i64,
    expires: Option<DateTime<Utc>>,
    observed_at: DateTime<Utc>,
}

async fn read_state(pool: &sqlx::PgPool, id: &str) -> StateRow {
    let row = sqlx::query(
        "select credential_state, last_error_reason, credential_revision, access_token_expires_at, credential_observed_at
         from provider_accounts where id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("read provider account row");
    StateRow {
        state: row.get("credential_state"),
        reason: row.get("last_error_reason"),
        revision: row.get("credential_revision"),
        expires: row.get("access_token_expires_at"),
        observed_at: row.get("credential_observed_at"),
    }
}

async fn read_credential_marker(pool: &sqlx::PgPool, id: &str) -> String {
    let row = sqlx::query("select provider_credentials_json from provider_accounts where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read credential json");
    let value: serde_json::Value = row.get("provider_credentials_json");
    value.to_string()
}

/// (a) 双向时间戳状态等级：AT 401 先写更大时间戳，在途 RT 携较早 observed_at 升级为终态；
/// 且 Banned 拒绝被 Invalid/Expired 覆盖降级。
#[tokio::test]
async fn bidirectional_rank_no_downgrade() {
    let Some(database) = TestDatabase::create("core_401_bidirectional").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());

    // --- RT 携带较早 observed_at 追上并升级 AT 401 先写的更大时间戳 ---
    seed_recoverable(&repo, "acct_bidir").await;
    let rev = CredentialRevision::new(1).unwrap();
    let t2 = Utc::now();
    let t1 = t2 - TimeDelta::minutes(5);
    // AT 401 在 T2 先写 Ready + AccessTokenExpired（Rank 0）
    repo.apply_state_change(AccountStateChange {
        account_id: ProviderAccountId::new("acct_bidir").unwrap(),
        expected_revision: rev,
        credential_state: CredentialState::Ready,
        observed_at: t2.into(),
        error_reason: Some(AccountErrorReason::AccessTokenExpired),
        message: None,
    })
    .await
    .expect("AT 401 write");
    let after_401 = read_state(&database.pool, "acct_bidir").await;
    assert_eq!(after_401.state, "ready");
    assert_eq!(after_401.reason.as_deref(), Some("access_token_expired"));

    // 在途 RT 携较早 observed_at(T1<T2) 写 Expired + CredentialExpired（Rank 2）→ 允许升级
    repo.apply_state_change(AccountStateChange {
        account_id: ProviderAccountId::new("acct_bidir").unwrap(),
        expected_revision: rev,
        credential_state: CredentialState::Expired,
        observed_at: t1.into(),
        error_reason: Some(AccountErrorReason::CredentialExpired),
        message: None,
    })
    .await
    .expect("in-flight RT upgrade despite earlier timestamp");
    let upgraded = read_state(&database.pool, "acct_bidir").await;
    assert_eq!(upgraded.state, "expired");
    assert_eq!(upgraded.reason.as_deref(), Some("credential_expired"));
    // credential_observed_at 单调不倒退，保持较大的 T2（PG 为微秒精度，按微秒比较）
    assert!(
        upgraded.observed_at.timestamp_micros() >= t2.timestamp_micros(),
        "observed_at must not regress"
    );

    // --- Banned 拒绝被 Invalid / Expired 覆盖 ---
    seed_recoverable(&repo, "acct_banned").await;
    repo.apply_state_change(AccountStateChange {
        account_id: ProviderAccountId::new("acct_banned").unwrap(),
        expected_revision: rev,
        credential_state: CredentialState::Banned,
        observed_at: Utc::now().into(),
        error_reason: Some(AccountErrorReason::AccountBanned),
        message: None,
    })
    .await
    .expect("write banned");
    for (state, reason) in [
        (
            CredentialState::Invalid,
            AccountErrorReason::CredentialInvalid,
        ),
        (
            CredentialState::Expired,
            AccountErrorReason::CredentialExpired,
        ),
    ] {
        let rejected = repo
            .apply_state_change(AccountStateChange {
                account_id: ProviderAccountId::new("acct_banned").unwrap(),
                expected_revision: rev,
                credential_state: state,
                observed_at: Utc::now().into(),
                error_reason: Some(reason),
                message: None,
            })
            .await;
        assert!(
            rejected.is_err(),
            "banned must reject downgrade to {state:?}"
        );
        let kept = read_state(&database.pool, "acct_banned").await;
        assert_eq!(kept.state, "banned");
        assert_eq!(kept.reason.as_deref(), Some("account_banned"));
    }

    database.close().await;
}

/// (b) 终态先提交后，迟到的瞬态退避 defer 被拒，状态与 revision 不变。
#[tokio::test]
async fn late_defer_after_terminal_is_rejected() {
    let Some(database) = TestDatabase::create("core_401_late_defer").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    seed_recoverable(&repo, "acct_late_defer").await;
    let rev = CredentialRevision::new(1).unwrap();
    repo.apply_state_change(AccountStateChange {
        account_id: ProviderAccountId::new("acct_late_defer").unwrap(),
        expected_revision: rev,
        credential_state: CredentialState::Expired,
        observed_at: Utc::now().into(),
        error_reason: Some(AccountErrorReason::CredentialExpired),
        message: None,
    })
    .await
    .expect("terminal write");
    let before = read_state(&database.pool, "acct_late_defer").await;

    let deferred = repo
        .defer_account_refresh(DeferAccountRefresh {
            account_id: ProviderAccountId::new("acct_late_defer").unwrap(),
            expected_revision: rev,
            expected_connection: connection("acct_late_defer", 1),
            next_refresh_at: (Utc::now() + TimeDelta::minutes(1)).into(),
            error_reason: Some(AccountErrorReason::AccessTokenExpired),
            message: None,
        })
        .await
        .expect("defer call");
    assert!(!deferred, "defer must be rejected once terminal");

    let after = read_state(&database.pool, "acct_late_defer").await;
    assert_eq!(after.state, "expired");
    assert_eq!(after.reason.as_deref(), Some("credential_expired"));
    assert_eq!(after.revision, before.revision);
    let next_refresh: Option<DateTime<Utc>> =
        sqlx::query_scalar("select next_refresh_at from provider_accounts where id = $1")
            .bind("acct_late_defer")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert!(next_refresh.is_none(), "defer must not set next_refresh_at");

    database.close().await;
}

/// (c) Banned 先于自动 RT 200 提交：无新 RT 不写库；带轮换新 RT 保存且 revision+1，但状态保持 Banned。
#[tokio::test]
async fn banned_survives_automatic_refresh_commit() {
    let Some(database) = TestDatabase::create("core_401_banned_commit").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    seed_recoverable(&repo, "acct_banned_commit").await;
    let rev = CredentialRevision::new(1).unwrap();
    repo.apply_state_change(AccountStateChange {
        account_id: ProviderAccountId::new("acct_banned_commit").unwrap(),
        expected_revision: rev,
        credential_state: CredentialState::Banned,
        observed_at: Utc::now().into(),
        error_reason: Some(AccountErrorReason::AccountBanned),
        message: None,
    })
    .await
    .expect("write banned");

    // 无新 RT：不写库，返回 Stale，revision 不变
    let no_rt = repo
        .commit_automatic_oauth_refresh(AutomaticRefreshCommit {
            account_id: ProviderAccountId::new("acct_banned_commit").unwrap(),
            expected_revision: rev,
            expected_connection: connection("acct_banned_commit", 1),
            observed_at: Utc::now().into(),
            target_ready_state: CredentialState::Ready,
            ready_credential: super::plaintext_credential("at-new"),
            rt_only_credential: None,
            has_new_at: false,
            new_at_expires_at: None,
            has_new_rt: false,
            native_refresh_plan: None,
            backoff_attempt: 1,
        })
        .await
        .expect("commit no-rt");
    assert!(matches!(no_rt, AutomaticRefreshOutcome::Stale));
    let kept = read_state(&database.pool, "acct_banned_commit").await;
    assert_eq!(kept.state, "banned");
    assert_eq!(kept.revision, 1);

    // 带轮换新 RT：保存新 RT、revision+1，但状态严格保持 Banned
    let with_rt = repo
        .commit_automatic_oauth_refresh(AutomaticRefreshCommit {
            account_id: ProviderAccountId::new("acct_banned_commit").unwrap(),
            expected_revision: rev,
            expected_connection: connection("acct_banned_commit", 1),
            observed_at: Utc::now().into(),
            target_ready_state: CredentialState::Ready,
            ready_credential: super::plaintext_credential("at-new"),
            rt_only_credential: Some(super::plaintext_credential("rt-rotated")),
            has_new_at: false,
            new_at_expires_at: None,
            has_new_rt: true,
            native_refresh_plan: None,
            backoff_attempt: 1,
        })
        .await
        .expect("commit rt-only");
    assert!(matches!(with_rt, AutomaticRefreshOutcome::Stale));
    let after = read_state(&database.pool, "acct_banned_commit").await;
    assert_eq!(after.state, "banned");
    assert_eq!(after.reason.as_deref(), Some("account_banned"));
    assert_eq!(after.revision, 2);
    assert!(
        read_credential_marker(&database.pool, "acct_banned_commit")
            .await
            .contains("rt-rotated"),
        "rotated refresh token must be persisted"
    );

    database.close().await;
}

/// (d) 并发 401 先缩短 access_token_expires_at=T_401，随后“无新 AT + 轮换新 RT”的 200 提交：
/// 新 RT 保存、revision+1、状态保持 Ready+AccessTokenExpired、access_token_expires_at 严格保持 T_401。
#[tokio::test]
async fn commit_no_new_at_preserves_shrunk_expiry() {
    let Some(database) = TestDatabase::create("core_401_shrink").await else {
        return;
    };
    let repo = PgProviderAccountRepository::new(database.pool.clone());
    seed_recoverable(&repo, "acct_shrink").await;
    let rev = CredentialRevision::new(1).unwrap();

    // 并发 401：固定并缩短 access_token_expires_at 到 T_401，写入 Ready + AccessTokenExpired
    let t_401 = Utc::now();
    let rejected = repo
        .record_oauth_access_token_rejected(OAuthAccessTokenRejected {
            account_id: ProviderAccountId::new("acct_shrink").unwrap(),
            expected_revision: rev,
            expected_connection: connection("acct_shrink", 1),
            observed_at: t_401.into(),
            message: Some("token_expired".to_owned()),
        })
        .await
        .expect("record 401");
    assert!(matches!(
        rejected,
        OAuthAccessTokenRejectedOutcome::RetainedForRefresh
    ));
    let shrunk = read_state(&database.pool, "acct_shrink").await;
    assert_eq!(shrunk.state, "ready");
    assert_eq!(shrunk.reason.as_deref(), Some("access_token_expired"));
    assert_eq!(shrunk.revision, 1);
    let t_401_db = shrunk.expires.expect("expiry shrunk to 401 instant");

    // 随后的 200 提交：无新 AT + 轮换新 RT（在 T_401 之后稍晚发生）
    let commit_at = t_401 + TimeDelta::minutes(1);
    let outcome = repo
        .commit_automatic_oauth_refresh(AutomaticRefreshCommit {
            account_id: ProviderAccountId::new("acct_shrink").unwrap(),
            expected_revision: rev,
            expected_connection: connection("acct_shrink", 1),
            observed_at: commit_at.into(),
            target_ready_state: CredentialState::Ready,
            ready_credential: super::plaintext_credential("at-unchanged"),
            rt_only_credential: Some(super::plaintext_credential("rt-rotated")),
            has_new_at: false,
            new_at_expires_at: None,
            has_new_rt: true,
            native_refresh_plan: None,
            backoff_attempt: 1,
        })
        .await
        .expect("commit no-new-at");

    let after = read_state(&database.pool, "acct_shrink").await;
    assert_eq!(after.state, "ready");
    assert_eq!(after.reason.as_deref(), Some("access_token_expired"));
    assert_eq!(after.revision, 2, "rotated RT must bump revision");
    assert_eq!(
        after.expires.expect("expiry stays"),
        t_401_db,
        "access_token_expires_at must stay at the 401-shrunk instant, not extended by old snapshot"
    );
    assert!(
        read_credential_marker(&database.pool, "acct_shrink")
            .await
            .contains("rt-rotated"),
        "rotated RT persisted"
    );
    // 两小时恢复窗未耗尽 -> Deferred；若已耗尽则 WindowExhausted，两者均不应恢复为干净 Ready
    assert!(matches!(
        outcome,
        AutomaticRefreshOutcome::Deferred | AutomaticRefreshOutcome::WindowExhausted
    ));

    database.close().await;
}
