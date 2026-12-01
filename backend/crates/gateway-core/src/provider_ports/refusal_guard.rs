//! 内容级 429 拒绝护栏与脱敏结构诊断的可丢失共享存储端口
//!
//! 存储侧只接收 Provider 派生的不可逆 HMAC 摘要与有界脱敏元数据，绝不接触用户原文。

use std::time::Duration;

use futures::future::BoxFuture;

use super::ProviderStoreError;
use crate::routing::ProviderKind;

/// 护栏检查结论
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalGuardDecision {
    /// 无有效拒绝记录，正常放行
    Allow,
    /// 拒绝窗口已过期，当前请求获得单飞探测租约，携带待核验的代次
    Probe {
        /// 探测开始时锁定的单调代次
        generation: u64,
    },
    /// 仍在拒绝退避窗口内，或已有并发探测在途
    Reject {
        /// 建议重试等待时间
        retry_after: Duration,
        /// 当前拒绝代次
        generation: u64,
        /// 连续裸 429 命中次数
        strikes: u32,
    },
}

/// 单次拒绝记录更新结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalGuardRecord {
    /// 新生成的单调代次
    pub generation: u64,
    /// 当前累计命中次数
    pub strikes: u32,
    /// 本次生效的退避时长
    pub cooldown: Duration,
}

/// 内容级 429 护栏与有界脱敏诊断端口
pub trait ProviderRefusalGuardPort: Send + Sync {
    /// 检查请求摘要是否处于拒绝退避或单飞探测状态
    fn check_or_acquire_probe<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        tenant_hash: &'a str,
        content_hmac: &'a str,
        probe_lease: Duration,
    ) -> BoxFuture<'a, Result<RefusalGuardDecision, ProviderStoreError>>;

    /// 记录一次上游精确裸 429，并按阶梯（30s -> 120s -> 300s）单调递增代次与冷却
    fn record_bare_429<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        tenant_hash: &'a str,
        content_hmac: &'a str,
        ladder_secs: &'a [u64],
        max_total_entries: usize,
        max_tenant_entries: usize,
    ) -> BoxFuture<'a, Result<RefusalGuardRecord, ProviderStoreError>>;

    /// 仅当当前代次与探测开始时一致时清除护栏状态（CAS），防止迟到探测覆盖新一轮拒绝
    fn clear_if_generation<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        tenant_hash: &'a str,
        content_hmac: &'a str,
        expected_generation: u64,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>>;

    /// 异步/最佳努力写入一条严格脱敏的结构诊断摘要到独立有界通道（绝不触碰主库与账务）
    fn append_redacted_diagnostic<'a>(
        &'a self,
        provider_kind: &'a ProviderKind,
        payload_json: &'a str,
        max_entries: usize,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), ProviderStoreError>>;
}

/// 默认空实现：未接入共享存储时完全透明放行，保证测试与单机向后兼容
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopProviderRefusalGuardPort;

impl ProviderRefusalGuardPort for NoopProviderRefusalGuardPort {
    fn check_or_acquire_probe<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        _content_hmac: &'a str,
        _probe_lease: Duration,
    ) -> BoxFuture<'a, Result<RefusalGuardDecision, ProviderStoreError>> {
        Box::pin(async { Ok(RefusalGuardDecision::Allow) })
    }

    fn record_bare_429<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        _content_hmac: &'a str,
        ladder_secs: &'a [u64],
        _max_total_entries: usize,
        _max_tenant_entries: usize,
    ) -> BoxFuture<'a, Result<RefusalGuardRecord, ProviderStoreError>> {
        let secs = ladder_secs.first().copied().unwrap_or(30);
        Box::pin(async move {
            Ok(RefusalGuardRecord {
                generation: 1,
                strikes: 1,
                cooldown: Duration::from_secs(secs),
            })
        })
    }

    fn clear_if_generation<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _tenant_hash: &'a str,
        _content_hmac: &'a str,
        _expected_generation: u64,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn append_redacted_diagnostic<'a>(
        &'a self,
        _provider_kind: &'a ProviderKind,
        _payload_json: &'a str,
        _max_entries: usize,
        _ttl: Duration,
    ) -> BoxFuture<'a, Result<(), ProviderStoreError>> {
        Box::pin(async { Ok(()) })
    }
}
