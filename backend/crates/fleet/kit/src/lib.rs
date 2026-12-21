//! 账号运维模块共享的宿主端口与值类型；不依赖网关领域或基础设施类型
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::{path::Path, time::Duration};

use async_trait::async_trait;
pub use gateway_plugin_sdk::{ErrorCode, PluginFault as Fault, SendState};
use serde_json::Value;

/// Free 新号导入和 Team 补位的来源分组。
pub const FREE_GROUP_NAME: &str = "GPT Free";
/// 成员回收与订阅降级的目标分组。
pub const IMAGE_GROUP_NAME: &str = "ChatGPT Image";

/// 以 `Rejected` 构造面向操作员的失败说明
#[must_use]
pub fn fault(message: &str) -> Fault {
    Fault::new(ErrorCode::Rejected, message)
}

/// 当前 Unix 毫秒时间
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// 把账号资料按长度至少 4 的连续连字符切分，并按字典序给出全部字段候选。
///
/// 每段只消费 4 个连字符作为分隔符，多出的连字符整体附到相邻字段：通常附到左侧
/// 字段末尾；左侧字段是第 0 个字段（邮箱）时优先附到右侧字段开头。只有恰好 4 个
/// 连字符时只返回原有切分。
#[must_use]
pub fn credential_field_candidates(value: &str) -> Vec<Vec<String>> {
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    let mut base = Vec::new();
    let mut extras = Vec::new();
    let mut start = 0usize;
    let mut pos = 0usize;
    while let Some(byte) = bytes.get(pos) {
        if *byte == b'-' {
            let run_start = pos;
            while bytes.get(pos) == Some(&b'-') {
                pos += 1;
            }
            let run_len = pos.saturating_sub(run_start);
            if run_len >= 4 {
                if let Some(field) = trimmed.get(start..run_start) {
                    base.push(field);
                }
                let boundary = base.len().saturating_sub(1);
                if run_len > 4 {
                    extras.push((boundary, "-".repeat(run_len - 4)));
                }
                start = pos;
            }
        } else {
            pos += 1;
        }
    }
    if let Some(field) = trimmed.get(start..) {
        base.push(field);
    }
    let mut fields = base.into_iter().map(str::to_owned).collect::<Vec<_>>();
    let mut candidates = Vec::new();
    expand_candidates(&mut fields, &extras, 0, &mut candidates);
    candidates
}

fn expand_candidates(
    fields: &mut [String],
    extras: &[(usize, String)],
    index: usize,
    candidates: &mut Vec<Vec<String>>,
) {
    let Some((boundary, extra)) = extras.get(index) else {
        candidates.push(fields.to_vec());
        return;
    };
    let preferred_left = *boundary != 0;
    for attach_left in [preferred_left, !preferred_left] {
        let target = if attach_left {
            *boundary
        } else {
            boundary.saturating_add(1)
        };
        let Some(field) = fields.get_mut(target) else {
            continue;
        };
        if attach_left {
            field.push_str(extra);
        } else {
            field.insert_str(0, extra);
        }
        expand_candidates(fields, extras, index + 1, candidates);
        let Some(field) = fields.get_mut(target) else {
            continue;
        };
        if attach_left {
            field.truncate(field.len().saturating_sub(extra.len()));
        } else {
            field.drain(..extra.len());
        }
    }
}

/// 一条带版本的文档
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    pub key: String,
    pub value: Value,
    pub version: u64,
    pub updated_at_ms: u64,
}

/// 一次出站 HTTP 请求；`url` 必须是绝对地址
#[derive(Debug, Clone)]
pub struct HttpCall {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
    pub timeout: Duration,
    pub maximum_response_bytes: usize,
}

/// 完整读入内存的响应
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

impl HttpReply {
    /// 按名称（忽略大小写）取第一个响应头
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }
}

/// 出站路径选择
#[derive(Debug, Clone)]
pub enum HttpRoute {
    /// 不经代理直接出站；允许本机回环（代理池）与公网
    Direct,
    /// 经指定网关账号绑定的固定出口；鉴权头仍由调用方提供
    Account {
        account_id: String,
        credential_revision: Option<u64>,
    },
}

/// 网关进程内向运维模块提供的全部能力
#[async_trait]
pub trait FleetHost: Send + Sync {
    /// 让 Provider 解析当前授权使用的公开客户端信息
    async fn oauth_client_profile(&self, _provider: &str) -> Result<Value, Fault> {
        Err(Fault::new(
            ErrorCode::Unsupported,
            "宿主不支持读取 OAuth 客户端配置",
        ))
    }

    /// 与插件宿主回调同名同义，仅支持：
    /// `host.state.get`、`host.state.put`、`host.auth.get`、`host.auth.get_runtime`、
    /// `host.auth.save`、`host.log`。返回 `(result, payload)`
    async fn call(
        &self,
        method: &str,
        params: Value,
        payload: Vec<u8>,
    ) -> Result<(Value, Vec<u8>), Fault>;

    /// 以内部主体调用网关自身的管理接口；`uri` 为以 `/` 开头的路径加可选查询串
    async fn admin_http(
        &self,
        method: &str,
        uri: &str,
        headers: Vec<(String, Vec<u8>)>,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<HttpReply, Fault>;

    /// 出站 HTTP；响应超过 `maximum_response_bytes` 时失败
    async fn http(&self, route: HttpRoute, call: HttpCall) -> Result<HttpReply, Fault>;

    async fn doc_get(&self, collection: &str, key: &str) -> Result<Option<Doc>, Fault>;

    /// `expected_version` 为 `None` 时只允许新建；为 `Some` 时必须与现有版本一致。
    /// 版本不符返回 `ErrorCode::Conflict`；成功返回写入后的版本
    async fn doc_put(
        &self,
        collection: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<u64, Fault>;

    /// 无条件覆盖；返回写入后的版本
    async fn doc_set(&self, collection: &str, key: &str, value: Value) -> Result<u64, Fault>;

    async fn doc_delete(&self, collection: &str, key: &str) -> Result<bool, Fault>;

    /// 按键升序返回集合内全部文档
    async fn doc_list(&self, collection: &str) -> Result<Vec<Doc>, Fault>;

    /// 运维模块的数据根目录；`runtime/` 下是预先解包的登录协议运行环境
    fn data_dir(&self) -> &Path;
}

/// 私有登录协议进程的一次性执行口
#[async_trait]
pub trait ProtocolRunner: Send + Sync {
    /// 以 `input` 作为标准输入启动一次协议进程，返回终态事件对象（含 `event` 字段）；
    /// 超时或进程异常返回失败。调用方负责构造输入与解释终态
    async fn run(&self, input: Value, timeout: Duration) -> Result<Value, Fault>;
}

/// 把已持有凭据的账号新建为网关账号
#[async_trait]
pub trait RsPusher: Send + Sync {
    /// 请求体为新建网关账号请求，返回该账号的导入结果
    async fn push(&self, payload: Value) -> Result<Value, Fault>;
}

/// 只传递任务终态和身份线索，禁止传递原始诊断或登录材料
pub struct AuthorizationOutcome {
    pub account_id: String,
    pub import_email: Option<String>,
    pub finished_at: u64,
    pub status: &'static str,
}

/// 网关账号的原生重新授权；Team 检测确认 OAuth 失效后用它提交
#[async_trait]
pub trait RsReauthorizer: Send + Sync {
    async fn authorization_outcomes(&self) -> Result<Vec<AuthorizationOutcome>, Fault> {
        Ok(Vec::new())
    }

    /// `request` 为 `{"accounts": [{"accountId"?, "email"?}]}`：优先按 RS 账号 ID 定位，ID 缺失或已删除时按邮箱唯一匹配。
    /// 返回 `{"inactive": bool, "results": [{"key", "accountId", "outcome", "code", "message", "requestId"}]}`；
    /// `key` 为请求里的账号 ID，没有 ID 时为 `email:<小写邮箱>`。
    /// `outcome` 为 `submitted`（已入队）、`active`（已有进行中的任务）或 `skipped`（未提交，`code` 说明原因）；
    /// 重新授权后台关闭时 `inactive` 为 true 且不提交任何账号
    async fn reauthorize(&self, request: Value) -> Result<Value, Fault>;

    /// 按 `requestId` 读取已提交任务的状态：`{requestId: {status, step, message, finishedAt}}`；
    /// 队列里已不存在的任务 `status` 为 `missing`
    async fn reauth_jobs(&self, request_ids: Vec<String>) -> Result<Value, Fault>;
}
