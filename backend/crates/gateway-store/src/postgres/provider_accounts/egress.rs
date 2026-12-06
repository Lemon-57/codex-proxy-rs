//! 附加出口水合、永久归属、幂等回执及设置事务

use std::{collections::HashMap, sync::Arc, time::Duration};

use gateway_admin::{
    model::audit::MutationAuditOperation,
    ports::store::{
        EGRESS_HOST, EGRESS_MAX_POSITION, EgressAccount, EgressAccountMember, EgressAccountsPage,
        EgressAccountsQuery, EgressCommit, EgressMemberReceipt, EgressReceipt, EgressRejection,
        EgressSettings, UpdateEgressSettings, egress_url_sha256, normalized_proxy_endpoint,
        parse_egress_member_url,
    },
};
use gateway_core::account::{EgressMember, OutboundProxy};
use sqlx::{Executor, FromRow, postgres::PgRow, types::Json};
use tokio::time::{Instant, timeout_at};

use super::*;

const RESOURCE: &str = "account egress";
const RECEIPT_READ_BUDGET: Duration = Duration::from_millis(1250);
const TRANSACTION_BUDGET: Duration = Duration::from_secs(5);

pub(super) fn hydrate_members(row: &PgRow) -> StoreResult<Arc<[EgressMember]>> {
    let members = get::<Json<Vec<(u16, String)>>>(row, "egress_members")?.0;
    members
        .into_iter()
        .map(|(position, url)| {
            let proxy = parse_egress_member_url(&url)
                .ok_or_else(|| invalid("invalid persisted egress proxy URL"))?;
            Ok(EgressMember::new(position, proxy))
        })
        .collect()
}

#[derive(FromRow)]
struct AccountRow {
    id: String,
    provider_kind: String,
    authentication_kind: String,
    plan_type: Option<String>,
    created_at: DateTime<Utc>,
    enabled: bool,
    credential_revision: i64,
    outbound_proxy_id: Option<String>,
    outbound_proxy_url: Option<String>,
}

#[derive(FromRow)]
struct MemberRow {
    account_id: String,
    position: i16,
    host: String,
    port: i32,
    proxy_url: String,
    created_at: DateTime<Utc>,
}

impl MemberRow {
    fn view(&self) -> AdminStoreResult<EgressAccountMember> {
        let proxy = parse_egress_member_url(&self.proxy_url).ok_or_else(invalid_state)?;
        let endpoint = proxy.dial_endpoint();
        if endpoint.host() != self.host || i32::from(endpoint.port()) != self.port {
            return Err(invalid_state());
        }
        Ok(EgressAccountMember {
            member: EgressMemberReceipt {
                position: u16::try_from(self.position).map_err(|_| invalid_state())?,
                endpoint: proxy.endpoint(),
                url_sha256: egress_url_sha256(&proxy),
            },
            created_at: self.created_at,
        })
    }
}

#[derive(FromRow)]
struct ProxyRow {
    id: String,
    proxy_url: String,
    enabled: bool,
}

#[derive(Default)]
struct AccountProxyUsage {
    proxy_ids: HashMap<String, usize>,
    endpoints: HashMap<(String, u16), usize>,
}

impl AccountProxyUsage {
    async fn load(tx: &mut Transaction<'_, Postgres>) -> AdminStoreResult<Self> {
        let bindings = sqlx::query_as::<_, (Option<String>, Option<String>)>(
            "select outbound_proxy_id, outbound_proxy_url from provider_accounts
             where outbound_proxy_id is not null or outbound_proxy_url is not null",
        )
        .fetch_all(&mut **tx)
        .await
        .map_err(sql_error)?;
        let mut usage = Self::default();
        for (proxy_id, url) in bindings {
            if let Some(id) = proxy_id {
                *usage.proxy_ids.entry(id).or_default() += 1;
            }
            if let Some(endpoint) = url.as_deref().and_then(normalized_proxy_endpoint) {
                *usage.endpoints.entry(endpoint).or_default() += 1;
            }
        }
        Ok(usage)
    }

    fn primary_usable(&self, row: Option<&ProxyRow>, proxy: Option<&OutboundProxy>) -> bool {
        let (Some(row), Some(proxy)) = (row, proxy) else {
            return false;
        };
        row.enabled
            && self.proxy_ids.get(&row.id) == Some(&1)
            && normalized_proxy_endpoint(proxy.expose_url())
                .and_then(|endpoint| self.endpoints.get(&endpoint))
                == Some(&1)
            && OutboundProxy::parse(&row.proxy_url)
                .is_ok_and(|saved| saved.expose_url() == proxy.expose_url())
    }
}

async fn proxies(
    tx: &mut Transaction<'_, Postgres>,
    ids: Option<&[&str]>,
) -> AdminStoreResult<Vec<ProxyRow>> {
    // 配置版本行已串行化代理写入，读取代理时不再获取行锁
    sqlx::query_as(
        "select id, proxy_url, enabled from outbound_proxies where $1::text[] is null or id = any($1)",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(sql_error)
}

#[derive(FromRow)]
struct SettingsRow {
    group_writes_enabled: bool,
    routing_enabled: bool,
    activated_at: Option<DateTime<Utc>>,
    revision: i64,
}

impl SettingsRow {
    fn view(self) -> AdminStoreResult<EgressSettings> {
        Ok(EgressSettings {
            group_writes_enabled: self.group_writes_enabled,
            routing_enabled: self.routing_enabled,
            activated_at: self.activated_at,
            revision: revision(self.revision)?,
        })
    }
}

async fn settings_row<'a>(
    executor: impl Executor<'a, Database = Postgres>,
    lock: bool,
) -> AdminStoreResult<SettingsRow> {
    const SELECT_FIELDS: &str =
        "select group_writes_enabled, routing_enabled, activated_at, revision
                                 from provider_account_egress_settings where id = 1";
    let statement = if lock {
        sqlx::AssertSqlSafe(format!("{SELECT_FIELDS} for update"))
    } else {
        sqlx::AssertSqlSafe(SELECT_FIELDS.to_owned())
    };
    sqlx::query_as(statement)
        .fetch_one(executor)
        .await
        .map_err(sql_error)
}

pub(super) async fn settings(pool: &PgPool) -> AdminStoreResult<EgressSettings> {
    settings_row(pool, false).await?.view()
}

pub(super) async fn list(
    pool: &PgPool,
    query: EgressAccountsQuery,
) -> AdminStoreResult<EgressAccountsPage> {
    let mut tx = pool.begin().await.map_err(sql_error)?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await
        .map_err(sql_error)?;
    let settings = settings_row(&mut *tx, false).await?;
    let limit = i64::from(query.limit.unwrap_or(200).clamp(1, 200));
    let mut rows = sqlx::query_as::<_, AccountRow>(
        "select id, provider_kind, authentication_kind, plan_type, created_at, enabled,
                credential_revision, outbound_proxy_id, outbound_proxy_url
         from provider_accounts where provider_kind = 'openai' and authentication_kind = 'oauth'
           and ($1::text is null or id = $1)
           and ($2::timestamptz is null or created_at >= $2)
           and ($3::text is null or id collate \"C\" > $3)
         order by id collate \"C\" limit $4",
    )
    .bind(&query.account_id)
    .bind(query.created_since)
    .bind(&query.after_id)
    .bind(limit + 1)
    .fetch_all(&mut *tx)
    .await
    .map_err(sql_error)?;
    if rows.is_empty() && query.account_id.is_some() {
        return Err(rejected(EgressRejection::AccountNotFound));
    }
    let has_next = i64::try_from(rows.len()).is_ok_and(|len| len > limit);
    if has_next {
        rows.pop();
    }
    let next_after_id = rows.last().filter(|_| has_next).map(|row| row.id.clone());
    let items = if rows.is_empty() {
        Vec::new()
    } else {
        account_views(&mut tx, rows).await?
    };
    tx.commit().await.map_err(sql_error)?;
    Ok(EgressAccountsPage {
        items,
        next_after_id,
        activated_at: settings.activated_at,
        group_writes_enabled: settings.group_writes_enabled,
        routing_enabled: settings.routing_enabled,
    })
}

async fn account_views(
    tx: &mut Transaction<'_, Postgres>,
    rows: Vec<AccountRow>,
) -> AdminStoreResult<Vec<EgressAccount>> {
    let ids = rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>();
    let proxy_ids = rows
        .iter()
        .filter_map(|row| row.outbound_proxy_id.as_deref())
        .collect::<Vec<_>>();
    let proxies = proxies(tx, Some(&proxy_ids)).await?;
    let proxies = proxies
        .iter()
        .map(|row| (row.id.as_str(), row))
        .collect::<HashMap<_, _>>();
    let usage = AccountProxyUsage::load(tx).await?;
    let mut members = HashMap::<String, Vec<EgressAccountMember>>::new();
    for row in member_rows(tx, &ids).await? {
        let member = row.view()?;
        members.entry(row.account_id).or_default().push(member);
    }
    rows.into_iter()
        .map(|row| {
            let saved = row
                .outbound_proxy_id
                .as_deref()
                .and_then(|id| proxies.get(id).copied());
            let primary = row
                .outbound_proxy_url
                .as_deref()
                .and_then(|url| OutboundProxy::parse(url).ok());
            Ok(EgressAccount {
                members: members.remove(&row.id).unwrap_or_default(),
                account_id: row.id,
                plan_type: row.plan_type,
                created_at: row.created_at,
                enabled: row.enabled,
                credential_revision: revision(row.credential_revision)?,
                outbound_proxy_id: row.outbound_proxy_id,
                outbound_proxy_endpoint: primary.as_ref().map(OutboundProxy::endpoint),
                primary_usable: usage.primary_usable(saved, primary.as_ref()),
                primary_url_sha256: primary.as_ref().map(egress_url_sha256),
            })
        })
        .collect()
}

async fn member_rows(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[&str],
) -> AdminStoreResult<Vec<MemberRow>> {
    sqlx::query_as(
        "select account_id, position, host, port, proxy_url, created_at
         from provider_account_egress_members where account_id = any($1::text[])
         order by account_id, position",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(sql_error)
}

async fn load_receipt<'a>(
    executor: impl Executor<'a, Database = Postgres>,
    key: &str,
) -> AdminStoreResult<Option<(String, Json<EgressReceipt>)>> {
    sqlx::query_as(
        "select request_sha256, result_json from provider_account_egress_commits where idempotency_key = $1",
    )
    .bind(key)
    .fetch_optional(executor)
    .await
    .map_err(sql_error)
}

async fn read_receipt(
    pool: &PgPool,
    key: &str,
    deadline: Instant,
) -> AdminStoreResult<Option<(String, Json<EgressReceipt>)>> {
    timeout_at(deadline, load_receipt(pool, key))
        .await
        .map_err(|_| rejected(EgressRejection::LockTimeout))?
}

pub(super) async fn receipt(pool: &PgPool, key: &str) -> AdminStoreResult<Option<EgressReceipt>> {
    Ok(
        read_receipt(pool, key, Instant::now() + RECEIPT_READ_BUDGET)
            .await?
            .map(|(_, Json(receipt))| receipt),
    )
}

fn replay(
    (digest, Json(mut receipt)): (String, Json<EgressReceipt>),
    command: &EgressCommit,
) -> AdminStoreResult<EgressReceipt> {
    if digest != command.request_sha256 {
        return Err(rejected(EgressRejection::IdempotencyConflict));
    }
    receipt.replayed = true;
    Ok(receipt)
}

pub(super) async fn commit(
    pool: &PgPool,
    command: EgressCommit,
    context: &MutationContext,
) -> AdminStoreResult<EgressReceipt> {
    let started = Instant::now();
    let deadline = started + TRANSACTION_BUDGET;
    let receipt_deadline = deadline.min(started + RECEIPT_READ_BUDGET);
    if let Some(receipt) = read_receipt(pool, &command.idempotency_key, receipt_deadline).await? {
        return replay(receipt, &command);
    }
    bounded_write(pool, deadline, async |tx| {
        commit_locked(tx, command, context).await
    })
    .await
}

async fn commit_locked(
    tx: &mut Transaction<'_, Postgres>,
    command: EgressCommit,
    context: &MutationContext,
) -> AdminStoreResult<Write<EgressReceipt>> {
    let config_revision = bump_config_revision_in_transaction(tx)
        .await
        .map_err(store_error)?;
    let id = command.account_id.as_str();
    let account = sqlx::query_as::<_, AccountRow>(
        "select id, provider_kind, authentication_kind, plan_type, created_at, enabled,
                credential_revision, outbound_proxy_id, outbound_proxy_url
         from provider_accounts where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(sql_error)?;
    // 同键的首次提交可能刚释放版本行锁，回执优先于账号删除或设置变化
    if let Some(receipt) = load_receipt(&mut **tx, &command.idempotency_key).await? {
        return Ok(Write::Replay(replay(receipt, &command)?));
    }
    let settings = settings_row(&mut **tx, false).await?;
    if !settings.group_writes_enabled {
        return Err(rejected(EgressRejection::WritesDisabled));
    }
    let account = account.ok_or_else(|| rejected(EgressRejection::AccountNotFound))?;
    if account.provider_kind != "openai" || account.authentication_kind != "oauth" {
        return Err(rejected(EgressRejection::UnsupportedAccount));
    }
    if account.created_at < settings.activated_at.ok_or_else(invalid_state)? {
        return Err(rejected(EgressRejection::AccountPredatesActivation));
    }
    if account.plan_type.as_deref() != Some(command.expected.plan_type.as_str()) {
        return Err(rejected(EgressRejection::PlanChanged));
    }
    let primary = account
        .outbound_proxy_url
        .as_deref()
        .and_then(|url| OutboundProxy::parse(url).ok());
    if account.outbound_proxy_id.as_deref() != Some(command.expected.outbound_proxy_id.as_str())
        || primary.as_ref().map(egress_url_sha256).as_deref()
            != Some(command.expected.primary_url_sha256.as_str())
    {
        return Err(rejected(EgressRejection::PrimaryChanged));
    }
    let proxies = proxies(tx, None).await?;
    let usage = AccountProxyUsage::load(tx).await?;
    let saved = proxies
        .iter()
        .find(|row| row.id == command.expected.outbound_proxy_id);
    if !usage.primary_usable(saved, primary.as_ref()) {
        return Err(rejected(EgressRejection::PrimaryUnavailable));
    }
    let ids = [id];
    let current = member_rows(tx, &ids).await?;
    let mut members = current
        .iter()
        .map(MemberRow::view)
        .collect::<AdminStoreResult<Vec<_>>>()?
        .into_iter()
        .map(|row| row.member)
        .collect::<Vec<_>>();
    if members.len() != command.expected.members.len()
        || members
            .iter()
            .zip(&command.expected.members)
            .any(|(current, expected)| {
                current.position != expected.position || current.endpoint != expected.endpoint
            })
    {
        return Err(rejected(EgressRejection::GroupChanged));
    }
    let after = members.last().map_or(0, |member| member.position);
    let add_count =
        u16::try_from(command.add.len()).map_err(|_| rejected(EgressRejection::InvalidRequest))?;
    if after.saturating_add(add_count) > EGRESS_MAX_POSITION {
        return Err(rejected(EgressRejection::GroupFull));
    }
    let occupied = proxies
        .iter()
        .filter_map(|row| normalized_proxy_endpoint(&row.proxy_url))
        .collect::<std::collections::HashSet<_>>();
    let mut positions = Vec::with_capacity(command.add.len());
    let mut ports = Vec::with_capacity(command.add.len());
    let mut urls = Vec::with_capacity(command.add.len());
    for (addition, expected) in command.add.iter().zip(after + 1..) {
        if addition.position != expected {
            return Err(rejected(EgressRejection::InvalidRequest));
        }
        let endpoint = addition.proxy.dial_endpoint();
        let key = (endpoint.host().to_owned(), endpoint.port());
        if occupied.contains(&key) || usage.endpoints.contains_key(&key) {
            return Err(rejected(EgressRejection::EndpointConflict));
        }
        positions.push(i16::try_from(addition.position).map_err(|_| invalid_state())?);
        ports.push(i32::from(endpoint.port()));
        urls.push(addition.proxy.expose_url());
        members.push(EgressMemberReceipt {
            position: addition.position,
            endpoint: addition.proxy.endpoint(),
            url_sha256: egress_url_sha256(&addition.proxy),
        });
    }
    let inserted = sqlx::query(
        "insert into provider_account_egress_members(account_id, position, host, port, proxy_url)
         select $1, added.position, $2, added.port, added.url
         from unnest($3::smallint[], $4::integer[], $5::text[]) as added(position, port, url)
         on conflict (host, port) do nothing",
    )
    .bind(id)
    .bind(EGRESS_HOST)
    .bind(positions)
    .bind(ports)
    .bind(urls)
    .execute(&mut **tx)
    .await
    .map_err(sql_error)?;
    if inserted.rows_affected() != u64::from(add_count) {
        return Err(rejected(EgressRejection::EndpointConflict));
    }
    let receipt = EgressReceipt {
        account_id: id.to_owned(),
        idempotency_key: command.idempotency_key,
        replayed: false,
        config_revision: admin_revision(config_revision)?,
        members,
    };
    sqlx::query(
        "insert into provider_account_egress_commits(idempotency_key, account_id, request_sha256, result_json)
         values ($1, $2, $3, $4)",
    )
    .bind(&receipt.idempotency_key)
    .bind(id)
    .bind(command.request_sha256)
    .bind(Json(&receipt))
    .execute(&mut **tx)
    .await
    .map_err(sql_error)?;
    append_admin_audit_event_in_transaction(
        tx,
        mutation_audit(
            context,
            MutationAuditOperation::AccountEgressCommit,
            id,
            vec!["egress_members".to_owned()],
        ),
        config_revision,
    )
    .await
    .map_err(store_error)?;
    Ok(Write::Commit(receipt))
}

pub(super) async fn update_settings(
    pool: &PgPool,
    command: UpdateEgressSettings,
    context: &MutationContext,
) -> AdminStoreResult<(EgressSettings, AdminRevision)> {
    bounded_write(pool, Instant::now() + TRANSACTION_BUDGET, async |tx| {
        let config_revision = bump_config_revision_in_transaction(tx).await.map_err(store_error)?;
        let current = settings_row(&mut **tx, true).await?.view()?;
        if current.revision.get() != command.expected_revision {
            return Err(rejected(EgressRejection::SettingsRevisionConflict));
        }
        let writes = command.group_writes_enabled.unwrap_or(current.group_writes_enabled);
        let routing = command.routing_enabled.unwrap_or(current.routing_enabled);
        let next = sqlx::query_as::<_, SettingsRow>(
            "update provider_account_egress_settings
             set group_writes_enabled = $1, routing_enabled = $2,
                 activated_at = case when $1 and activated_at is null then clock_timestamp() else activated_at end,
                 revision = revision + 1, updated_at = clock_timestamp()
             where id = 1 returning group_writes_enabled, routing_enabled, activated_at, revision",
        )
        .bind(writes)
        .bind(routing)
        .fetch_one(&mut **tx)
        .await
        .map_err(sql_error)?
        .view()?;
        let fields = [
            (writes != current.group_writes_enabled, "group_writes_enabled"),
            (routing != current.routing_enabled, "routing_enabled"),
            (next.activated_at != current.activated_at, "activated_at"),
        ]
        .into_iter()
        .filter(|(changed, _)| *changed)
        .map(|(_, field)| field.to_owned())
        .collect();
        append_admin_audit_event_in_transaction(
            tx,
            mutation_audit(context, MutationAuditOperation::AccountEgressSettingsUpdate, "1", fields),
            config_revision,
        )
        .await
        .map_err(store_error)?;
        Ok(Write::Commit((next, admin_revision(config_revision)?)))
    })
    .await
}

enum Write<T> {
    Commit(T),
    Replay(T),
}

async fn bounded_write<T>(
    pool: &PgPool,
    deadline: Instant,
    operation: impl AsyncFnOnce(&mut Transaction<'_, Postgres>) -> AdminStoreResult<Write<T>>,
) -> AdminStoreResult<T> {
    let mut tx = timeout_at(deadline, pool.begin())
        .await
        .map_err(|_| rejected(EgressRejection::LockTimeout))?
        .map_err(sql_error)?;
    let result = timeout_at(deadline, async {
        sqlx::query("set transaction isolation level read committed")
            .execute(&mut *tx)
            .await
            .map_err(sql_error)?;
        // PostgreSQL 17 起额外在服务端限制事务寿命；应用截止时间覆盖较低版本和连接等待
        sqlx::query(
            "select set_config('lock_timeout', '2s', true), set_config('statement_timeout', '5s', true),
                    case when current_setting('transaction_timeout', true) is not null
                         then set_config('transaction_timeout', '5s', true) end",
        )
        .execute(&mut *tx)
        .await
        .map_err(sql_error)?;
        operation(&mut tx).await
    }).await.unwrap_or_else(|_| Err(rejected(EgressRejection::LockTimeout)));

    // 不在客户端取消已经发出的 COMMIT，否则无法区分提交与回滚
    match result {
        Ok(Write::Commit(value)) if Instant::now() < deadline => {
            tx.commit().await.map_err(sql_error)?;
            Ok(value)
        }
        Ok(Write::Replay(value)) => {
            tx.rollback().await.map_err(sql_error)?;
            Ok(value)
        }
        result => {
            let error = result
                .err()
                .unwrap_or_else(|| rejected(EgressRejection::LockTimeout));
            Err(match tx.rollback().await {
                Ok(()) => error,
                Err(cleanup) => error.with_cleanup(cleanup),
            })
        }
    }
}

fn revision(value: i64) -> AdminStoreResult<AdminRevision> {
    AdminRevision::new(u64::try_from(value).map_err(|_| invalid_state())?)
        .map_err(|_| invalid_state())
}

fn invalid_state() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        RESOURCE,
        "invalid persisted egress data",
    )
}

fn rejected(rejection: EgressRejection) -> AdminStoreError {
    AdminStoreError::egress(RESOURCE, rejection)
}

fn timed_out(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::PoolTimedOut)
        || error.as_database_error().is_some_and(|error| {
            matches!(error.code().as_deref(), Some("55P03" | "57014" | "25P04"))
        })
}

fn sql_error(source: sqlx::Error) -> AdminStoreError {
    if timed_out(&source) {
        return rejected(EgressRejection::LockTimeout).with_source(source);
    }
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        RESOURCE,
        "egress query failed",
    )
    .with_source(source)
}

fn store_error(error: StoreError) -> AdminStoreError {
    if let StoreError::Unavailable {
        source: Some(source),
        ..
    } = &error
        && source.downcast_ref::<sqlx::Error>().is_some_and(timed_out)
    {
        return rejected(EgressRejection::LockTimeout).with_source(error);
    }
    admin_store_error(RESOURCE, error)
}
