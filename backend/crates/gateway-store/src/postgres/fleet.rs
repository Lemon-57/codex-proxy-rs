//! 账号运维模块文档的 PostgreSQL 持久化与首次访问建表

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::AdminError,
    ports::fleet::{FleetRecord, FleetStore},
};
use sqlx::PgPool;
use tokio::sync::OnceCell;

const MAX_NAME_CHARS: usize = 200;

/// 运维文档存储；首次访问时在同一事务中取咨询锁并幂等建表
pub struct PgFleetStore {
    pool: PgPool,
    schema_ready: OnceCell<()>,
}

impl PgFleetStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            schema_ready: OnceCell::new(),
        }
    }

    async fn ensure_schema(&self) -> Result<(), AdminError> {
        self.schema_ready
            .get_or_try_init(|| async {
                let mut transaction = self.pool.begin().await.map_err(database_unavailable)?;
                sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 739219))")
                    .bind("fleet_documents")
                    .execute(&mut *transaction)
                    .await
                    .map_err(database_unavailable)?;
                sqlx::query(
                    "create table if not exists fleet_documents (
                        collection text collate \"C\" not null,
                        doc_key text collate \"C\" not null,
                        value jsonb not null,
                        version bigint not null default 1,
                        updated_at timestamptz not null default now(),
                        primary key (collection, doc_key)
                    )",
                )
                .execute(&mut *transaction)
                .await
                .map_err(database_unavailable)?;
                transaction.commit().await.map_err(database_unavailable)?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[async_trait]
impl FleetStore for PgFleetStore {
    async fn get(&self, collection: &str, key: &str) -> Result<Option<FleetRecord>, AdminError> {
        validate_name(collection, "集合")?;
        validate_name(key, "文档键")?;
        self.ensure_schema().await?;
        let row = sqlx::query_as::<_, RecordRow>(
            "select doc_key, value, version, updated_at
             from fleet_documents
             where collection = $1 and doc_key = $2",
        )
        .bind(collection)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(database_unavailable)?;
        row.map(decode_record).transpose()
    }

    async fn put(
        &self,
        collection: &str,
        key: &str,
        value: serde_json::Value,
        expected_version: Option<u64>,
    ) -> Result<u64, AdminError> {
        validate_name(collection, "集合")?;
        validate_name(key, "文档键")?;
        self.ensure_schema().await?;
        let expected_version = expected_version
            .map(i64::try_from)
            .transpose()
            .map_err(|_| version_conflict())?;
        let version = sqlx::query_scalar::<_, i64>(
            "with updated as (
                 update fleet_documents
                    set value = $3, version = version + 1, updated_at = now()
                  where collection = $1
                    and doc_key = $2
                    and $4::bigint is not null
                    and version = $4::bigint
                 returning version
             ),
             inserted as (
                 insert into fleet_documents (collection, doc_key, value, version, updated_at)
                 select $1, $2, $3, 1, now()
                  where $4::bigint is null
                 on conflict (collection, doc_key) do nothing
                 returning version
             )
             select version from updated
             union all
             select version from inserted
             limit 1",
        )
        .bind(collection)
        .bind(key)
        .bind(sqlx::types::Json(value))
        .bind(expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(database_unavailable)?;
        match version {
            Some(version) => decode_version(version),
            None => Err(version_conflict()),
        }
    }

    async fn set(
        &self,
        collection: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<u64, AdminError> {
        validate_name(collection, "集合")?;
        validate_name(key, "文档键")?;
        self.ensure_schema().await?;
        let version = sqlx::query_scalar::<_, i64>(
            "insert into fleet_documents (collection, doc_key, value, version, updated_at)
             values ($1, $2, $3, 1, now())
             on conflict (collection, doc_key) do update
                set value = excluded.value,
                    version = fleet_documents.version + 1,
                    updated_at = now()
             returning version",
        )
        .bind(collection)
        .bind(key)
        .bind(sqlx::types::Json(value))
        .fetch_one(&self.pool)
        .await
        .map_err(database_unavailable)?;
        decode_version(version)
    }

    async fn delete(&self, collection: &str, key: &str) -> Result<bool, AdminError> {
        validate_name(collection, "集合")?;
        validate_name(key, "文档键")?;
        self.ensure_schema().await?;
        let result = sqlx::query(
            "delete from fleet_documents
             where collection = $1 and doc_key = $2",
        )
        .bind(collection)
        .bind(key)
        .execute(&self.pool)
        .await
        .map_err(database_unavailable)?;
        Ok(result.rows_affected() > 0)
    }

    async fn list(&self, collection: &str) -> Result<Vec<FleetRecord>, AdminError> {
        validate_name(collection, "集合")?;
        self.ensure_schema().await?;
        let rows = sqlx::query_as::<_, RecordRow>(
            "select doc_key, value, version, updated_at
             from fleet_documents
             where collection = $1
             order by doc_key asc",
        )
        .bind(collection)
        .fetch_all(&self.pool)
        .await
        .map_err(database_unavailable)?;
        rows.into_iter().map(decode_record).collect()
    }
}

type RecordRow = (
    String,
    sqlx::types::Json<serde_json::Value>,
    i64,
    DateTime<Utc>,
);

fn validate_name(value: &str, field: &str) -> Result<(), AdminError> {
    if value.is_empty()
        || value.chars().count() > MAX_NAME_CHARS
        || value.chars().any(char::is_control)
    {
        return Err(AdminError::invalid(format!(
            "{field}不能为空、不能超过 {MAX_NAME_CHARS} 个字符，且不能包含控制字符"
        )));
    }
    Ok(())
}

fn decode_record((key, value, version, updated_at): RecordRow) -> Result<FleetRecord, AdminError> {
    Ok(FleetRecord {
        key,
        value: value.0,
        version: decode_version(version)?,
        updated_at,
    })
}

fn decode_version(version: i64) -> Result<u64, AdminError> {
    u64::try_from(version)
        .map_err(|source| AdminError::unavailable("文档存储返回异常版本").with_source(source))
}

fn version_conflict() -> AdminError {
    AdminError::conflict("文档版本已变化，请刷新后重试")
}

fn database_unavailable(source: sqlx::Error) -> AdminError {
    AdminError::unavailable("文档存储暂不可用").with_source(source)
}
