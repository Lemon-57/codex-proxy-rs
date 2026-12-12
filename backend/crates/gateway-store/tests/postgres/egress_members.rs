//! 验证附加出口持久归属、管理事务交错及账号的真实水合路径

use std::{
    num::NonZeroU32,
    time::{Duration, SystemTime},
};

use chrono::Utc;
use gateway_admin::{
    model::{
        MutationActor, MutationContext, PageSize,
        accounts::{AccountListQuery, UpdateAccount},
        proxies::{AccountProxySelection, ImportProxyBinding, NewProxy, UpdateProxy},
    },
    ports::{proxy::ProxyStore, store::*},
};
use gateway_core::{
    account::{
        AccountStateChange, CredentialCasOutcome, CredentialCasUpdate, CredentialState,
        OpaqueProviderData, OutboundProxy, PlaintextCredential, ProviderAccountId,
        ProviderAccountStore, ProviderAccountUpdate, ProviderRefreshQuery, QuotaObservation,
        QuotaState, QuotaWriteOutcome, UpstreamConnection,
    },
    error::StoreErrorKind,
    routing::{AccountGroupId, ProviderKind},
};
use gateway_store::{
    ConflictKind, StoreError,
    postgres::{
        ImportProviderAccounts, PgAccountGroupRepository, PgAdminAccountStore,
        PgProviderAccountRepository, PgProxyRepository, ProviderAccountAdminRepository,
        ProviderAccountAdminScope, ProviderAccountRepository,
    },
};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::{PgPool, Postgres, Transaction};

use super::{
    TestDatabase, admin_account_store, observability_query_budget,
    provider_accounts::{account, audit},
};

const ACCOUNT: &str = "acct_egress";
const PRIMARY: &str = "http://UsEr:Pa-Ss_~@127.0.0.1:28900/";
const ADDITION: &str = "http://member:Test-Secret_~@127.0.0.1:30001/";

fn context() -> MutationContext {
    MutationContext {
        actor: MutationActor::AdminApiKey,
        request_id: "req_egress_test".to_owned(),
    }
}

async fn change_settings(
    store: &PgAdminAccountStore,
    writes: Option<bool>,
    routing: Option<bool>,
) -> EgressSettings {
    let expected_revision = store.egress_settings().await.unwrap().revision.get();
    store
        .update_egress_settings(
            UpdateEgressSettings {
                expected_revision,
                group_writes_enabled: writes,
                routing_enabled: routing,
            },
            &context(),
        )
        .await
        .unwrap()
        .0
}

async fn seed(pool: &PgPool, id: &str, primary: &str) {
    let repository = PgProviderAccountRepository::new(pool.clone());
    let mut input = account(id, id);
    input.has_refresh_token = true;
    input.outbound_proxy = Some(OutboundProxy::parse(primary).unwrap());
    repository.insert_provider_account(input).await.unwrap();
}

async fn account_view(store: &PgAdminAccountStore, id: &str) -> EgressAccount {
    store
        .egress_accounts(EgressAccountsQuery {
            account_id: Some(id.to_owned()),
            created_since: None,
            after_id: None,
            limit: None,
        })
        .await
        .unwrap()
        .items
        .remove(0)
}

fn command(view: &EgressAccount, key: &str, url: &str) -> EgressCommit {
    let position = view.members.last().map_or(1, |row| row.member.position + 1);
    EgressCommit {
        account_id: ProviderAccountId::new(&view.account_id).unwrap(),
        idempotency_key: key.to_owned(),
        request_sha256: hex::encode(Sha256::digest(format!("{}:{key}:{url}", view.account_id))),
        expected: EgressExpectedAccount {
            outbound_proxy_id: view.outbound_proxy_id.clone().unwrap(),
            primary_url_sha256: view.primary_url_sha256.clone().unwrap(),
            plan_type: view.plan_type.clone().unwrap(),
            members: view
                .members
                .iter()
                .map(|row| EgressMemberExpectation {
                    position: row.member.position,
                    endpoint: row.member.endpoint.clone(),
                })
                .collect(),
        },
        add: vec![EgressAddition {
            position,
            proxy: parse_egress_member_url(url).unwrap(),
        }],
    }
}

async fn write_state(pool: &PgPool) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "select config_revision, (select count(*) from provider_account_egress_members),
                (select count(*) from provider_account_egress_commits),
                (select count(*) from admin_audit_events where action = 'account.egress.commit')
         from runtime_settings where id = 1",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn hydration_keeps_members_in_all_account_reads_and_when_routing_is_off() {
    let Some(db) = TestDatabase::create("egress_hydration").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    let repository = PgProviderAccountRepository::new(db.pool.clone());
    let groups = PgAccountGroupRepository::new(db.pool.clone(), observability_query_budget());
    let id = ProviderAccountId::new(ACCOUNT).unwrap();
    let kind = ProviderKind::new("openai").unwrap();
    let group = AccountGroupId::new("grp_0123456789abcdef0123456789abcdef").unwrap();
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    sqlx::query("insert into account_groups (id, name, color, created_at, updated_at) values ($1, 'egress group', '#336699FF', now(), now())")
        .bind(group.as_str()).execute(&db.pool).await.unwrap();
    sqlx::query("insert into account_group_accounts (account_group_id, provider_account_id, created_at) values ($1, $2, now())")
        .bind(group.as_str()).bind(ACCOUNT).execute(&db.pool).await.unwrap();
    let view = account_view(&store, ACCOUNT).await;
    let receipt = store
        .commit_egress(command(&view, "hydrate-01", ADDITION), &context())
        .await
        .unwrap();
    assert_eq!(receipt.members[0].endpoint, "http://127.0.0.1:30001/");
    let core = repository.get_account(&id).await.unwrap().unwrap();
    assert!(core.egress().declared);
    assert_eq!(core.egress().members[0].position(), 1);
    assert_eq!(
        core.egress().members[0].proxy().max_websocket_connections(),
        0
    );
    assert_eq!(core.outbound_proxy().unwrap().expose_url(), PRIMARY);
    let exported = repository
        .export_provider_accounts(
            ProviderAccountAdminScope {
                provider_kind: kind.to_string(),
            },
            vec![id.to_string()],
        )
        .await
        .unwrap();
    assert_eq!(
        exported[0].summary.egress_members.as_ref(),
        core.egress().members.as_ref()
    );
    let now = SystemTime::now();
    let refresh = repository
        .list_refresh_candidates(ProviderRefreshQuery::new(
            kind.clone(),
            now + Duration::from_secs(7200),
            now,
            now,
            vec![],
            NonZeroU32::new(10).unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(refresh[0].account.egress(), core.egress());
    assert_eq!(
        repository.list_for_provider(&kind, false).await.unwrap()[0].egress(),
        core.egress()
    );
    let plugin =
        ProviderAccountRepository::list_plugin_accounts(&repository, Some(kind.as_str()), None, 10)
            .await
            .unwrap();
    assert_eq!(
        plugin[0].egress_members.as_ref(),
        core.egress().members.as_ref()
    );
    let grouped = store
        .load_accounts_in_enabled_groups(std::slice::from_ref(&id), std::slice::from_ref(&group))
        .await
        .unwrap();
    let endpoints = vec![core.egress().members[0].endpoint().clone()];
    assert_eq!(grouped[0].egress_endpoints, endpoints);
    let page = store
        .list_accounts(
            AccountListQuery {
                plan_type: None,
                supplier: None,
                page: 1,
                page_size: PageSize::new(20).unwrap(),
                provider_kind: Some(kind),
                group_filter: None,
                search: None,
                status: None,
                sort: None,
            },
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(page.items[0].account.egress_endpoints, endpoints);
    // 分组统计只返回状态，但这条路径也必须通过严格水合
    assert_eq!(
        groups
            .load_account_group_members(&[group])
            .await
            .unwrap()
            .len(),
        1
    );

    change_settings(&store, None, Some(false)).await;
    let disabled = repository.get_account(&id).await.unwrap().unwrap();
    assert!(disabled.egress().declared && disabled.egress().members.is_empty());
    assert_eq!(disabled.outbound_proxy(), core.outbound_proxy());
    sqlx::query("update outbound_proxies set enabled = false where id = $1")
        .bind(view.outbound_proxy_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let blocked = repository.get_account(&id).await.unwrap().unwrap();
    assert!(blocked.egress_blocked());
    let details = store.load_account_record(&id).await.unwrap().unwrap();
    assert!(details.egress_declared);
    assert_eq!(details.egress_endpoints, endpoints);
    assert!(details.effective_outbound_proxy().is_none());

    // 无组账号从真实行水合时不声明出口组，详情与列表都没有附加端点且主出口未阻断
    let plain_id = ProviderAccountId::new("acct_egress_plain").unwrap();
    seed(
        &db.pool,
        plain_id.as_str(),
        "http://plain:plain-pass@127.0.0.1:28901/",
    )
    .await;
    let plain = repository.get_account(&plain_id).await.unwrap().unwrap();
    assert!(!plain.egress().declared && plain.egress().members.is_empty());
    assert!(!plain.egress_blocked());
    let record = store.load_account_record(&plain_id).await.unwrap().unwrap();
    assert!(!record.egress_declared && record.egress_endpoints.is_empty());
    assert!(!record.egress_primary_blocked());
    let listed = store
        .list_accounts(
            AccountListQuery {
                plan_type: None,
                supplier: None,
                page: 1,
                page_size: PageSize::new(20).unwrap(),
                provider_kind: Some(ProviderKind::new("openai").unwrap()),
                group_filter: None,
                search: None,
                status: None,
                sort: None,
            },
            Default::default(),
        )
        .await
        .unwrap();
    let row = listed
        .items
        .iter()
        .find(|item| item.account.id == plain_id.as_str())
        .unwrap();
    assert!(!row.account.egress_declared && row.account.egress_endpoints.is_empty());

    db.close().await;
}

#[tokio::test]
async fn member_commits_preserve_account_cas_and_primary_changes_still_fence_connection_writes() {
    let Some(db) = TestDatabase::create("egress_cas").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    let repository = PgProviderAccountRepository::new(db.pool.clone());
    let id = ProviderAccountId::new(ACCOUNT).unwrap();
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let before = repository.get_account(&id).await.unwrap().unwrap();
    let view = account_view(&store, ACCOUNT).await;
    let expected_connection = UpstreamConnection::for_account(&before);
    let observed_at = SystemTime::now();
    let observation = QuotaObservation {
        merge_base: None,
        account_id: id.clone(),
        expected_revision: before.revision(),
        expected_connection: Some(expected_connection.clone()),
        quota: OpaqueProviderData::new(json!({"marker":"egress"}).as_object().unwrap().clone()),
        quota_pause: None,
        plan_type: None,
        observed_at,
        state: QuotaState::allowed(observed_at),
    };
    let change = AccountStateChange {
        account_id: id.clone(),
        expected_revision: before.revision(),
        credential_state: CredentialState::Ready,
        observed_at,
        error_reason: None,
        message: None,
    };
    let cookie = CredentialCasUpdate::new(
        id.clone(), before.revision(), ProviderAccountUpdate {
            account_id: id.clone(), name: before.name().to_owned(), email: None, plan_type: None,
        },
        PlaintextCredential::new(json!({"access_token":"fixture", "cookies":[{"name":"__cf_bm", "value":"fixture-cookie"}]}).as_object().unwrap().clone()),
        true, before.access_token_expires_at(), before.next_refresh_at(),
    ).unwrap().preserving_profile().preserving_access_token_expiry();
    let row_before: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(a) from provider_accounts a where id = $1")
            .bind(ACCOUNT)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    store
        .commit_egress(command(&view, "cas-keep-01", ADDITION), &context())
        .await
        .unwrap();
    let row_after: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(a) from provider_accounts a where id = $1")
            .bind(ACCOUNT)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row_after, row_before);
    assert_eq!(
        repository
            .compare_and_swap_quota(observation.clone())
            .await
            .unwrap(),
        QuotaWriteOutcome::Updated
    );
    repository
        .apply_state_change_for_connection(change.clone(), expected_connection.clone())
        .await
        .unwrap();

    sqlx::query(
        "update provider_accounts set outbound_proxy_url = 'http://127.0.0.1:28901/' where id = $1",
    )
    .bind(ACCOUNT)
    .execute(&db.pool)
    .await
    .unwrap();
    let observed_at = SystemTime::now();
    assert_eq!(
        repository
            .compare_and_swap_quota(QuotaObservation {
                observed_at,
                ..observation
            })
            .await
            .unwrap(),
        QuotaWriteOutcome::Conflict
    );
    assert_eq!(
        repository
            .apply_state_change_for_connection(
                AccountStateChange {
                    observed_at,
                    ..change
                },
                expected_connection
            )
            .await
            .unwrap_err()
            .kind(),
        StoreErrorKind::Conflict
    );

    // Cookie 写回使用凭据版本 CAS；加入成员不会推进凭据版本
    assert!(matches!(
        repository
            .compare_and_swap_credential(cookie)
            .await
            .unwrap(),
        CredentialCasOutcome::Updated(_)
    ));
    let current = repository.load_current_credential(&id).await.unwrap();
    assert_eq!(
        current.credential.expose_to_provider()["cookies"][0]["value"],
        "fixture-cookie"
    );
    db.close().await;
}

async fn hold_config(tx: &mut Transaction<'_, Postgres>) -> i32 {
    sqlx::query("update runtime_settings set config_revision = config_revision + 1 where id = 1")
        .execute(&mut **tx)
        .await
        .unwrap();
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

async fn wait_for_blocked_writer(db: &TestDatabase, blocker: i32) {
    tokio::time::timeout(Duration::from_millis(1500), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity
                 where $1 = any(pg_blocking_pids(pid)) and query like 'update runtime_settings%')",
            )
            .bind(blocker)
            .fetch_one(&db.admin)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("writer waited on the configuration revision row");
}

#[tokio::test]
async fn commit_waits_for_delete_primary_change_and_write_switch() {
    for (change, rejected) in [
        (
            "delete from provider_accounts where id = 'acct_egress'",
            EgressRejection::AccountNotFound,
        ),
        (
            "update provider_accounts set outbound_proxy_url = 'http://127.0.0.1:28901/' where id = 'acct_egress'",
            EgressRejection::PrimaryChanged,
        ),
        (
            "update provider_account_egress_settings set group_writes_enabled = false where id = 1",
            EgressRejection::WritesDisabled,
        ),
    ] {
        let Some(db) = TestDatabase::create("egress_interleave").await else {
            return;
        };
        let store = admin_account_store(&db.pool);
        change_settings(&store, Some(true), None).await;
        seed(&db.pool, ACCOUNT, PRIMARY).await;
        let command = command(&account_view(&store, ACCOUNT).await, "interleave", ADDITION);
        let state = write_state(&db.pool).await;
        let mut other = db.pool.begin().await.unwrap();
        let blocker = hold_config(&mut other).await;
        let submit = tokio::spawn(async move { store.commit_egress(command, &context()).await });
        wait_for_blocked_writer(&db, blocker).await;
        sqlx::query(sqlx::AssertSqlSafe(change))
            .execute(&mut *other)
            .await
            .unwrap();
        other.commit().await.unwrap();
        assert_eq!(
            submit.await.unwrap().unwrap_err().egress_rejection(),
            Some(rejected)
        );
        assert_eq!(
            write_state(&db.pool).await,
            (state.0 + 1, state.1, state.2, state.3)
        );
        db.close().await;
    }
}

#[tokio::test]
async fn concurrent_idempotency_replays_and_preserves_deleted_account_ownership() {
    let Some(db) = TestDatabase::create("egress_replay").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    let repository = PgProviderAccountRepository::new(db.pool.clone());
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let account = account_view(&store, ACCOUNT).await;
    let state = write_state(&db.pool).await;
    let context = context();
    let (left, right) = tokio::join!(
        store.commit_egress(command(&account, "same-commit", ADDITION), &context),
        store.commit_egress(command(&account, "same-commit", ADDITION), &context),
    );
    let first = left.unwrap();
    let second = right.unwrap();
    assert_ne!(first.replayed, second.replayed);
    assert_eq!(first.config_revision, second.config_revision);
    assert_eq!(write_state(&db.pool).await, (state.0 + 1, 1, 1, 1));
    assert!(
        repository
            .set_provider_account_enabled(ACCOUNT, false)
            .await
            .unwrap()
    );
    assert!(repository.delete_provider_account(ACCOUNT).await.unwrap());
    let (left, right) = tokio::join!(
        store.commit_egress(command(&account, "same-commit", ADDITION), &context),
        store.commit_egress(command(&account, "same-commit", ADDITION), &context),
    );
    assert!(left.unwrap().replayed && right.unwrap().replayed);
    let conflict = store
        .commit_egress(
            command(&account, "same-commit", "http://member:pw@127.0.0.1:30002/"),
            &context,
        )
        .await
        .unwrap_err();
    assert_eq!(
        conflict.egress_rejection(),
        Some(EgressRejection::IdempotencyConflict)
    );
    let missing = store
        .egress_accounts(EgressAccountsQuery {
            account_id: Some(ACCOUNT.to_owned()),
            created_since: None,
            after_id: None,
            limit: None,
        })
        .await
        .unwrap_err();
    assert_eq!(
        missing.egress_rejection(),
        Some(EgressRejection::AccountNotFound)
    );
    seed(&db.pool, "acct_other", "http://127.0.0.1:28902/").await;
    let current = account_view(&store, "acct_other").await;
    let collision = store
        .commit_egress(command(&current, "other-commit", ADDITION), &context)
        .await
        .unwrap_err();
    assert_eq!(
        collision.egress_rejection(),
        Some(EgressRejection::EndpointConflict)
    );
    assert_eq!(write_state(&db.pool).await, (state.0 + 1, 1, 1, 1));
    db.close().await;
}

#[tokio::test]
async fn lock_timeout_and_total_transaction_timeout_roll_back_members_receipt_revision_and_audit() {
    let Some(db) = TestDatabase::create("egress_deadlines").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let view = account_view(&store, ACCOUNT).await;
    let state = write_state(&db.pool).await;
    let mut locker = db.pool.begin().await.unwrap();
    sqlx::query("select id from provider_accounts where id = $1 for update")
        .bind(ACCOUNT)
        .execute(&mut *locker)
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let error = store
        .commit_egress(command(&view, "lock-delay", ADDITION), &context())
        .await
        .unwrap_err();
    assert_eq!(error.egress_rejection(), Some(EgressRejection::LockTimeout));
    assert!((Duration::from_secs(2)..Duration::from_secs(4)).contains(&start.elapsed()));
    locker.rollback().await.unwrap();
    assert_eq!(write_state(&db.pool).await, state);

    sqlx::raw_sql("create function egress_test_delay() returns trigger language plpgsql as $$
        begin perform pg_sleep(1.4); return null; end; $$;
        create trigger delay_revision before update on runtime_settings for each statement execute function egress_test_delay();
        create trigger delay_members before insert on provider_account_egress_members for each statement execute function egress_test_delay();
        create trigger delay_receipt before insert on provider_account_egress_commits for each statement execute function egress_test_delay();
        create trigger delay_audit before insert on admin_audit_events for each statement execute function egress_test_delay();")
        .execute(&db.pool).await.unwrap();
    let start = std::time::Instant::now();
    let error = store
        .commit_egress(command(&view, "total-delay", ADDITION), &context())
        .await
        .unwrap_err();
    assert_eq!(error.egress_rejection(), Some(EgressRejection::LockTimeout));
    assert!((Duration::from_millis(4800)..Duration::from_secs(7)).contains(&start.elapsed()));
    assert_eq!(write_state(&db.pool).await, state);
    db.close().await;
}

#[tokio::test]
async fn activation_plan_and_primary_cas_use_committed_facts_and_canonical_urls() {
    let Some(db) = TestDatabase::create("egress_activation").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    seed(&db.pool, "acct_old", "http://127.0.0.1:28901/").await;
    let initial = store.egress_settings().await.unwrap();
    assert!(
        initial.activated_at.is_none() && !initial.group_writes_enabled && initial.routing_enabled
    );
    let mut locker = db.pool.begin().await.unwrap();
    let pid = hold_config(&mut locker).await;
    let enable = {
        let store = store.clone();
        tokio::spawn(async move { change_settings(&store, Some(true), None).await })
    };
    wait_for_blocked_writer(&db, pid).await;
    let before_release: chrono::DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *locker)
        .await
        .unwrap();
    locker.commit().await.unwrap();
    let activated = enable.await.unwrap();
    assert!(activated.activated_at.unwrap() >= before_release);
    let stale = store
        .update_egress_settings(
            UpdateEgressSettings {
                expected_revision: initial.revision.get(),
                group_writes_enabled: Some(false),
                routing_enabled: None,
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        stale.egress_rejection(),
        Some(EgressRejection::SettingsRevisionConflict)
    );
    let old = account_view(&store, "acct_old").await;
    let old_error = store
        .commit_egress(command(&old, "old-commit", ADDITION), &context())
        .await
        .unwrap_err();
    assert_eq!(
        old_error.egress_rejection(),
        Some(EgressRejection::AccountPredatesActivation)
    );
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let initial = account_view(&store, ACCOUNT).await;
    let legacy = "HTTP://UsEr:Pa-Ss_~@127.0.0.1:28900";
    sqlx::query("update provider_accounts set outbound_proxy_url = $1 where id = $2")
        .bind(legacy)
        .bind(ACCOUNT)
        .execute(&db.pool)
        .await
        .unwrap();
    let readback = account_view(&store, ACCOUNT).await;
    assert_eq!(readback.primary_url_sha256, initial.primary_url_sha256);
    assert_eq!(
        readback.primary_url_sha256.as_deref(),
        Some(hex::encode(Sha256::digest(PRIMARY)).as_str())
    );
    assert!(readback.primary_usable);
    assert_eq!(
        readback.outbound_proxy_endpoint.as_deref(),
        Some("http://127.0.0.1:28900/")
    );

    for (sql, rejected) in [
        (
            "update provider_accounts set plan_type = 'prolite' where id = 'acct_egress'",
            EgressRejection::PlanChanged,
        ),
        (
            "update provider_accounts set plan_type = 'pro', outbound_proxy_url = 'http://user:Pa-Ss_~@127.0.0.1:28900/' where id = 'acct_egress'",
            EgressRejection::PrimaryChanged,
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&db.pool)
            .await
            .unwrap();
        let error = store
            .commit_egress(command(&initial, "cas-reject", ADDITION), &context())
            .await
            .unwrap_err();
        assert_eq!(error.egress_rejection(), Some(rejected));
    }
    sqlx::query("update provider_accounts set outbound_proxy_url = $1 where id = $2")
        .bind(legacy)
        .bind(ACCOUNT)
        .execute(&db.pool)
        .await
        .unwrap();
    let known_proxy = initial.outbound_proxy_id.as_deref().unwrap();
    sqlx::query("update outbound_proxies set proxy_url = $1 where id = $2")
        .bind(legacy)
        .bind(known_proxy)
        .execute(&db.pool)
        .await
        .unwrap();

    seed(&db.pool, "acct_sharing", "socks5h://127.1.2.3:28900").await;
    assert!(!account_view(&store, ACCOUNT).await.primary_usable);
    let shared = store
        .commit_egress(command(&initial, "shared-primary", ADDITION), &context())
        .await
        .unwrap_err();
    assert_eq!(
        shared.egress_rejection(),
        Some(EgressRejection::PrimaryUnavailable)
    );
    sqlx::query("delete from provider_accounts where id = 'acct_sharing'")
        .execute(&db.pool)
        .await
        .unwrap();

    sqlx::query(
        "insert into outbound_proxies (id, name, proxy_url, enabled)
        values ('proxy_reserved_collision', 'historic proxy', 'socks5h://localhost:30001', false)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let occupied = store
        .commit_egress(
            command(&initial, "disabled-proxy-conflict", ADDITION),
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        occupied.egress_rejection(),
        Some(EgressRejection::EndpointConflict)
    );
    sqlx::query("delete from outbound_proxies where id = 'proxy_reserved_collision'")
        .execute(&db.pool)
        .await
        .unwrap();

    let receipt = store
        .commit_egress(command(&initial, "cas-success", ADDITION), &context())
        .await
        .unwrap();
    assert_eq!(
        receipt.members[0].url_sha256,
        hex::encode(Sha256::digest(ADDITION))
    );
    let disabled = change_settings(&store, Some(false), Some(false)).await;
    let enabled = change_settings(&store, Some(true), None).await;
    assert_eq!(disabled.activated_at, activated.activated_at);
    assert_eq!(enabled.activated_at, activated.activated_at);
    let audit_count: i64 = sqlx::query_scalar(
        "select count(*) from admin_audit_events where action = 'account.egress.settings.update'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(audit_count, 3);
    db.close().await;
}

#[tokio::test]
async fn ordinary_proxy_creation_update_assignment_and_import_reject_reserved_endpoints() {
    let Some(db) = TestDatabase::create("egress_reserved").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    let proxies = PgProxyRepository::new(db.pool.clone());
    let accounts = PgProviderAccountRepository::new(db.pool.clone());
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let view = account_view(&store, ACCOUNT).await;
    store
        .commit_egress(command(&view, "reserve-owner", ADDITION), &context())
        .await
        .unwrap();
    assert!(
        accounts
            .set_provider_account_enabled(ACCOUNT, false)
            .await
            .unwrap()
    );
    assert!(accounts.delete_provider_account(ACCOUNT).await.unwrap());
    let current_account = "acct_b1_survivor";
    seed(&db.pool, current_account, PRIMARY).await;
    let state = write_state(&db.pool).await;
    let mut binding = OutboundProxy::parse(ADDITION).unwrap();
    for value in [
        ADDITION,
        "socks5h://alias:secret@127.99.9.1:30001",
        "http://[::1]:32767/",
        "http://LOCALHOST.:30000/",
        "http://[::ffff:127.0.0.2]:30002/",
        "http://a:b@0.0.0.0:30003/",
        "http://a:b@0x0:30004/",
        "socks5://a:b@0:30005",
        "http://a:b@[::ffff:0.0.0.0]:30006/",
        "http://a:b@[::]:30007/",
    ] {
        binding = OutboundProxy::parse(value).unwrap();
        let error = proxies
            .create(
                NewProxy {
                    name: "reserved".into(),
                    proxy: binding.clone(),
                    location: None,
                    auto_location: false,
                    test: None,
                },
                &context(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.egress_rejection(),
            Some(EgressRejection::EndpointReserved)
        );
    }
    let current = proxies
        .get(view.outbound_proxy_id.as_deref().unwrap())
        .await
        .unwrap();
    let changed = proxies
        .update(
            UpdateProxy {
                id: current.id,
                revision: current.revision,
                proxy: Some(binding.clone()),
                name: current.name,
                enabled: None,
                location: None,
                auto_location: None,
                max_websocket_connections: None,
                test: None,
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        changed.egress_rejection(),
        Some(EgressRejection::EndpointReserved)
    );
    sqlx::query("insert into outbound_proxies (id, name, proxy_url) values ('proxy_legacy_reserved', 'old reserved', $1)")
        .bind(binding.expose_url()).execute(&db.pool).await.unwrap();
    for selection in [
        AccountProxySelection::Url(binding.clone()),
        AccountProxySelection::Saved("proxy_legacy_reserved".to_owned()),
    ] {
        let error = store
            .update_account(
                UpdateAccount {
                    account_id: current_account.to_owned(),
                    outbound_proxy: Some(selection),
                    enabled: true,
                    name: None,
                    notes: None,
                    supplier: None,
                    manual_starts_at: None,
                    manual_expires_at: None,
                    platform_icon: None,
                    concurrency_limit: None,
                    weight: Default::default(),
                    model_access: None,
                    group_ids: Vec::new(),
                },
                &context(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.egress_rejection(),
            Some(EgressRejection::EndpointReserved)
        );
    }
    for saved in [false, true] {
        let id = "acct_reserved_import";
        let mut input = account(id, id);
        input.outbound_proxy = (!saved).then(|| binding.clone());
        let error = accounts
            .import_provider_accounts(ImportProviderAccounts {
                settings: None,
                outbound_proxy: saved.then(|| ImportProxyBinding {
                    id: "proxy_legacy_reserved".to_owned(),
                    proxy: binding.clone(),
                }),
                scope: ProviderAccountAdminScope {
                    provider_kind: "openai".to_owned(),
                },
                accounts: vec![input],
                audit: audit("audit_reserved", "import_document", id),
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StoreError::Conflict {
                kind: ConflictKind::EgressEndpointReserved,
                ..
            }
        ));
    }
    assert_eq!(
        proxies
            .reserve_import("proxy_legacy_reserved")
            .await
            .err()
            .unwrap()
            .egress_rejection(),
        Some(EgressRejection::EndpointReserved)
    );
    assert_eq!(write_state(&db.pool).await, state);
    for endpoint in [
        "http://proxy.example.invalid:30001/",
        "http://127.0.0.1:29999/",
        "http://127.0.0.1:32768/",
    ] {
        let ordinary = proxies
            .create(
                NewProxy {
                    name: endpoint.to_owned(),
                    proxy: OutboundProxy::parse(endpoint).unwrap(),
                    location: None,
                    auto_location: false,
                    test: None,
                },
                &context(),
            )
            .await
            .unwrap();
        assert_eq!(ordinary.record.proxy.endpoint(), endpoint);
    }
    db.close().await;
}

#[tokio::test]
async fn locked_receipt_precedes_account_deletion_and_closed_writes() {
    let Some(db) = TestDatabase::create("egress_locked_receipt").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let input = command(
        &account_view(&store, ACCOUNT).await,
        "locked-replay",
        ADDITION,
    );
    let state = write_state(&db.pool).await;
    let digest = input.request_sha256.clone();
    let receipt = EgressReceipt {
        account_id: ACCOUNT.to_owned(),
        idempotency_key: input.idempotency_key.clone(),
        replayed: false,
        config_revision: gateway_admin::model::Revision::new((state.0 + 1).try_into().unwrap())
            .unwrap(),
        members: vec![EgressMemberReceipt {
            position: 1,
            endpoint: input.add[0].proxy.endpoint(),
            url_sha256: hex::encode(Sha256::digest(ADDITION)),
        }],
    };
    let mut blocker = db.pool.begin().await.unwrap();
    let pid = hold_config(&mut blocker).await;
    let retry = tokio::spawn(async move { store.commit_egress(input, &context()).await });
    wait_for_blocked_writer(&db, pid).await;
    sqlx::query("insert into provider_account_egress_commits (idempotency_key, account_id, request_sha256, result_json) values ($1, $2, $3, $4)")
        .bind(&receipt.idempotency_key).bind(ACCOUNT).bind(digest).bind(sqlx::types::Json(&receipt)).execute(&mut *blocker).await.unwrap();
    sqlx::query("delete from provider_accounts where id = $1")
        .bind(ACCOUNT)
        .execute(&mut *blocker)
        .await
        .unwrap();
    sqlx::query(
        "update provider_account_egress_settings set group_writes_enabled = false where id = 1",
    )
    .execute(&mut *blocker)
    .await
    .unwrap();
    blocker.commit().await.unwrap();
    assert_eq!(
        retry.await.unwrap().unwrap(),
        EgressReceipt {
            replayed: true,
            ..receipt
        }
    );
    assert_eq!(
        write_state(&db.pool).await,
        (state.0 + 1, state.1, state.2 + 1, state.3)
    );
    db.close().await;
}

#[tokio::test]
async fn egress_listing_filters_provider_auth_and_creation_time_before_byte_order_pagination() {
    let Some(db) = TestDatabase::create("egress_pagination").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    let repository = PgProviderAccountRepository::new(db.pool.clone());
    let t0 = change_settings(&store, Some(true), None)
        .await
        .activated_at
        .unwrap();
    for (id, provider, auth, offset) in [
        ("acct_a", "openai", "oauth", 2_i64),
        ("acct_A", "openai", "oauth", 0),
        ("acct_-", "openai", "oauth", 1),
        ("acct_0", "openai", "api_key", 1),
        ("acct_B", "antigravity", "oauth", 1),
        ("acct_1", "openai", "oauth", -1),
    ] {
        let mut input = account(id, id);
        input.provider_kind = provider.to_owned();
        input.authentication_kind = auth.to_owned();
        repository.insert_provider_account(input).await.unwrap();
        sqlx::query("update provider_accounts set created_at = $2 where id = $1")
            .bind(id)
            .bind(t0 + chrono::TimeDelta::microseconds(offset))
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let mut cursor = None;
    for (id, next) in [
        ("acct_-", Some("acct_-")),
        ("acct_A", Some("acct_A")),
        ("acct_a", None),
    ] {
        let page = store
            .egress_accounts(EgressAccountsQuery {
                account_id: None,
                created_since: Some(t0),
                after_id: cursor,
                limit: Some(1),
            })
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].account_id, id);
        assert_eq!(page.next_after_id.as_deref(), next);
        cursor = page.next_after_id;
    }
    db.close().await;
}

#[tokio::test]
async fn primary_availability_requires_saved_enabled_matching_and_exclusive_proxy() {
    let Some(db) = TestDatabase::create("egress_primary_unavailable").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    seed(&db.pool, "acct_other", "http://127.0.0.1:28902/").await;
    let initial = account_view(&store, ACCOUNT).await;
    assert!(initial.primary_usable);
    let proxy_id = initial.outbound_proxy_id.as_deref().unwrap();
    let other_proxy_id = account_view(&store, "acct_other")
        .await
        .outbound_proxy_id
        .unwrap();
    let before = write_state(&db.pool).await;
    // 在独立夹具中模拟历史悬空绑定，正常外键约束会阻止这种状态
    sqlx::query(
        "alter table provider_accounts drop constraint provider_accounts_outbound_proxy_id_fkey",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    for (change, restore, arg, undo) in [
        (
            "update outbound_proxies set enabled = false where id = $1",
            "update outbound_proxies set enabled = true where id = $1",
            proxy_id,
            proxy_id,
        ),
        (
            "update outbound_proxies set proxy_url = 'http://127.0.0.1:28904/' where id = $1",
            "update outbound_proxies set proxy_url = 'http://UsEr:Pa-Ss_~@127.0.0.1:28900/' where id = $1",
            proxy_id,
            proxy_id,
        ),
        (
            "update provider_accounts set outbound_proxy_id = $1 where id = 'acct_other'",
            "update provider_accounts set outbound_proxy_id = $1 where id = 'acct_other'",
            proxy_id,
            &other_proxy_id,
        ),
        (
            "delete from outbound_proxies where id = $1",
            "insert into outbound_proxies (id, name, proxy_url) values ($1, 'restored fixture', 'http://UsEr:Pa-Ss_~@127.0.0.1:28900/')",
            proxy_id,
            proxy_id,
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(change))
            .bind(arg)
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(
            !account_view(&store, ACCOUNT).await.primary_usable,
            "{change}"
        );
        let error = store
            .commit_egress(
                command(&initial, "primary-unavailable", ADDITION),
                &context(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.egress_rejection(),
            Some(EgressRejection::PrimaryUnavailable),
            "{change}"
        );
        assert_eq!(write_state(&db.pool).await, before);
        sqlx::query(sqlx::AssertSqlSafe(restore))
            .bind(undo)
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(account_view(&store, ACCOUNT).await.primary_usable);
    }
    db.close().await;
}

#[tokio::test]
async fn commit_rejects_stale_group_full_group_unsupported_accounts_and_gaps() {
    let Some(db) = TestDatabase::create("egress_commit_validation").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let initial = account_view(&store, ACCOUNT).await;
    let state = write_state(&db.pool).await;
    let mut invalid = command(&initial, "position-gap", ADDITION);
    invalid.add[0].position = 2;
    assert_eq!(
        store
            .commit_egress(invalid, &context())
            .await
            .unwrap_err()
            .egress_rejection(),
        Some(EgressRejection::InvalidRequest)
    );
    for (provider, auth) in [("openai", "api_key"), ("antigravity", "oauth")] {
        sqlx::query("update provider_accounts set provider_kind = $1, authentication_kind = $2 where id = $3")
            .bind(provider).bind(auth).bind(ACCOUNT).execute(&db.pool).await.unwrap();
        let error = store
            .commit_egress(command(&initial, "unsupported", ADDITION), &context())
            .await
            .unwrap_err();
        assert_eq!(
            error.egress_rejection(),
            Some(EgressRejection::UnsupportedAccount)
        );
    }
    assert_eq!(write_state(&db.pool).await, state);
    sqlx::query("update provider_accounts set provider_kind = 'openai', authentication_kind = 'oauth' where id = $1").bind(ACCOUNT).execute(&db.pool).await.unwrap();
    sqlx::query("insert into provider_account_egress_members (account_id, position, host, port, proxy_url)
        select $1, p, '127.0.0.1', 30000 + p, 'http://user:pass@127.0.0.1:' || (30000 + p)::text || '/' from generate_series(1,31) as p")
        .bind(ACCOUNT).execute(&db.pool).await.unwrap();
    let state = write_state(&db.pool).await;
    let full = account_view(&store, ACCOUNT).await;
    assert_eq!(full.members.len(), 31);
    for (view, rejection) in [
        (&initial, EgressRejection::GroupChanged),
        (&full, EgressRejection::GroupFull),
    ] {
        let error = store
            .commit_egress(
                command(view, "group-limit", "http://u:p@127.0.0.1:30100/"),
                &context(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.egress_rejection(), Some(rejection));
        assert_eq!(write_state(&db.pool).await, state);
    }
    db.close().await;
}

#[tokio::test]
async fn member_commit_checks_live_account_urls_and_rolls_back_partial_and_duplicate_inserts() {
    let Some(db) = TestDatabase::create("egress_batch_conflicts").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    seed(&db.pool, "acct_other", "http://127.0.0.1:28902/").await;
    let other = account_view(&store, "acct_other").await;
    store
        .commit_egress(command(&other, "other-owner", ADDITION), &context())
        .await
        .unwrap();
    sqlx::query("update provider_accounts set outbound_proxy_url = 'socks5://a:b@0:30003' where id = 'acct_other'").execute(&db.pool).await.unwrap();
    let current = account_view(&store, ACCOUNT).await;
    let first = "http://u:p@127.0.0.1:30002/";
    let state = write_state(&db.pool).await;
    for second in [ADDITION, first, "http://u:p@127.0.0.1:30003/"] {
        let mut batch = command(&current, "batch-conflict", first);
        batch.add.push(EgressAddition {
            position: 2,
            proxy: parse_egress_member_url(second).unwrap(),
        });
        let error = store.commit_egress(batch, &context()).await.unwrap_err();
        assert_eq!(
            error.egress_rejection(),
            Some(EgressRejection::EndpointConflict)
        );
        assert_eq!(write_state(&db.pool).await, state);
        assert!(account_view(&store, ACCOUNT).await.members.is_empty());
    }
    db.close().await;
}

#[tokio::test]
async fn account_decoder_requires_each_egress_column_in_a_valid_postgres_row() {
    use gateway_store::postgres::ProviderAccountSummary;
    use std::error::Error as _;
    let Some(db) = TestDatabase::create("egress_missing_columns").await else {
        return;
    };
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let select = |egress_columns: &str| {
        sqlx::AssertSqlSafe(format!(
        "select a.*, true as outbound_proxy_enabled, 0::bigint as outbound_proxy_max_websocket_connections,
        false as auto_location, null::text as location_country, null::text as location_region,
        null::text as location_city, null::text as location_timezone, {egress_columns}
        from provider_accounts a where id = $1"
    ))
    };
    let row = sqlx::query(select(
        "'[]'::jsonb as egress_members, true as egress_routing",
    ))
    .bind(ACCOUNT)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(
        ProviderAccountSummary::try_from(row)
            .unwrap()
            .egress_routing
    );
    for (projection, missing) in [
        ("true as egress_routing", "egress_members"),
        ("'[]'::jsonb as egress_members", "egress_routing"),
    ] {
        let row = sqlx::query(select(projection))
            .bind(ACCOUNT)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let error = ProviderAccountSummary::try_from(row).unwrap_err();
        assert!(matches!(&error, StoreError::InvalidData { message, .. } if message == missing));
        assert!(error.source().is_some());
    }
    db.close().await;
}

#[tokio::test]
async fn connection_pool_timeout_maps_to_egress_lock_timeout() {
    use sqlx::postgres::PgPoolOptions;
    let Some(db) = TestDatabase::create("egress_pool_timeout").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let current = account_view(&store, ACCOUNT).await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(950))
        .connect_with(db.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let held = pool.acquire().await.unwrap();
    let limited = admin_account_store(&pool);
    let error = limited
        .commit_egress(command(&current, "pool-timeout", ADDITION), &context())
        .await
        .unwrap_err();
    assert_eq!(error.egress_rejection(), Some(EgressRejection::LockTimeout));
    drop(held);
    pool.close().await;
    db.close().await;
}

#[tokio::test]
async fn plugin_create_import_cannot_replace_authentication_on_a_grouped_account() {
    use gateway_admin::model::provider_credentials::{
        CredentialImportCommit, PreparedCredentialCreate, PreparedCredentialImport,
        ProviderDocument,
    };
    let Some(db) = TestDatabase::create("egress_import_auth_kind").await else {
        return;
    };
    let store = admin_account_store(&db.pool);
    change_settings(&store, Some(true), None).await;
    seed(&db.pool, ACCOUNT, PRIMARY).await;
    let other_id = "acct_ungrouped";
    seed(&db.pool, other_id, "http://127.0.0.1:28902/").await;
    store
        .commit_egress(
            command(
                &account_view(&store, ACCOUNT).await,
                "group-owner",
                ADDITION,
            ),
            &context(),
        )
        .await
        .unwrap();
    let input = |id: &str, auth_kind: &str| {
        let kind = ProviderKind::new("openai").unwrap();
        CredentialImportCommit {
            outbound_proxy: None,
            settings: None,
            prepared: PreparedCredentialImport {
                provider_kind: kind.clone(),
                credentials: vec![PreparedCredentialCreate {
                    preserve_catalog_etag: None,
                    account_id: ProviderAccountId::new("acct_new_import").unwrap(),
                    provider_kind: kind,
                    model_access: None,
                    outbound_proxy: None,
                    name: "same identity import".to_owned(),
                    email: None,
                    upstream_user_id: Some(id.to_owned()),
                    upstream_account_id: None,
                    plan_type: Some("pro".to_owned()),
                    authentication_kind: auth_kind.to_owned(),
                    provider_material: ProviderDocument::new(OpaqueProviderData::new(
                        json!({"fixture":"replacement"})
                            .as_object()
                            .unwrap()
                            .clone(),
                    )),
                    has_refresh_token: false,
                    access_token_expires_at: None,
                    next_refresh_at: None,
                    enabled: true,
                    credential_state: CredentialState::Ready,
                    credential_observed_at: Utc::now(),
                }],
            },
        }
    };
    let row_before: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(a) from provider_accounts a where id = $1")
            .bind(ACCOUNT)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let before = write_state(&db.pool).await;
    let error = store
        .commit_credential_import(input(ACCOUNT, "api_key"), &context())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);
    let row_after: serde_json::Value =
        sqlx::query_scalar("select to_jsonb(a) from provider_accounts a where id = $1")
            .bind(ACCOUNT)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row_before, row_after);
    assert_eq!(write_state(&db.pool).await, before);
    store
        .commit_credential_import(input(ACCOUNT, "oauth"), &context())
        .await
        .unwrap();
    assert_eq!(account_view(&store, ACCOUNT).await.members.len(), 1);
    store
        .commit_credential_import(input(other_id, "api_key"), &context())
        .await
        .unwrap();
    let actual: String =
        sqlx::query_scalar("select authentication_kind from provider_accounts where id = $1")
            .bind(other_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(actual, "api_key");
    db.close().await;
}
