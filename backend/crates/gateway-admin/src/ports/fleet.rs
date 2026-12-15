//! 账号运维模块的文档存储端口；集合与键由调用方约定，存储层不解释内容

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::model::AdminError;

/// 一条带版本的文档记录
#[derive(Debug, Clone, PartialEq)]
pub struct FleetRecord {
    pub key: String,
    pub value: serde_json::Value,
    pub version: u64,
    pub updated_at: DateTime<Utc>,
}

/// 运维模块只取得按集合分组的文档读写用例，不接触 SQL 或其它表
#[async_trait]
pub trait FleetStore: Send + Sync {
    async fn get(&self, collection: &str, key: &str) -> Result<Option<FleetRecord>, AdminError>;

    /// `expected_version` 为 `None` 时只允许新建；为 `Some` 时必须与现有版本一致。
    /// 版本不符返回 conflict；成功返回写入后的版本
    async fn put(
        &self,
        collection: &str,
        key: &str,
        value: serde_json::Value,
        expected_version: Option<u64>,
    ) -> Result<u64, AdminError>;

    /// 无条件覆盖；返回写入后的版本
    async fn set(
        &self,
        collection: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<u64, AdminError>;

    async fn delete(&self, collection: &str, key: &str) -> Result<bool, AdminError>;

    /// 按键升序返回集合内全部记录
    async fn list(&self, collection: &str) -> Result<Vec<FleetRecord>, AdminError>;
}

/// 管理入口交给运维模块的一次请求；`path` 为 `/api/admin/fleet/` 之后的部分，不含前导斜杠
#[derive(Debug, Clone)]
pub struct FleetRequest {
    pub method: String,
    pub path: String,
    /// 原始查询串，不含 `?`
    pub query: String,
    pub body: Vec<u8>,
}

/// 面向操作员的失败说明；`status` 为应返回的 HTTP 状态码
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetFailure {
    pub status: u16,
    pub message: String,
}

/// 运维模块的管理请求入口；调用方已完成管理员鉴权
#[async_trait]
pub trait FleetGateway: Send + Sync {
    async fn handle(&self, request: FleetRequest) -> Result<serde_json::Value, FleetFailure>;
}
