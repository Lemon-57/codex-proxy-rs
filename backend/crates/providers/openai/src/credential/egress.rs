//! OpenAI 的账号级出口选择、租约分配与失败归因合同

use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, Ordering},
};

use gateway_core::{
    account::{AccountConcurrency, EgressMember, OutboundProxy, ProviderAccount},
    engine::{AttemptContext, ModelRequestId},
    error::ProviderError,
    provider_ports::ProviderConcurrencyPool,
    upstream::ProxyEndpoint,
};

use crate::transport::client::{CodexBackendClient, CodexClientError};
pub use crate::transport::client::{
    EgressContinuationLocator, EgressContinuationState, dial_proxy,
};

/// 下游 WebSocket 与 HTTP 会话的粘滞身份属于不同的命名空间
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum EgressStickyKey<'a> {
    DownstreamWebSocket(&'a str),
    SessionAffinity(&'a str),
}

pub struct EgressHints<'a> {
    pub request_id: &'a ModelRequestId,
    pub sticky_key: Option<EgressStickyKey<'a>>,
    /// 已解析的上游响应 ID，精确续接标志来自共同的传输需求判定
    pub response_id: Option<&'a str>,
    pub exact_websocket_continuation: bool,
}

#[derive(Debug)]
struct EgressInFlightGuard;

/// 租约独占在途占用，传输只共享本 attempt 的累计发送标记
#[derive(Debug)]
pub struct EgressAssignment {
    proxy: Option<OutboundProxy>,
    position: u16,
    endpoint: Option<ProxyEndpoint>,
    _in_flight: Option<EgressInFlightGuard>,
    possibly_sent: Arc<AtomicBool>,
}

impl EgressAssignment {
    #[must_use]
    pub fn primary(account: &ProviderAccount) -> Self {
        Self::new(0, dial_proxy(account).cloned())
    }

    #[must_use]
    pub fn member(member: &EgressMember) -> Self {
        Self::new(member.position(), Some(member.proxy().clone()))
    }

    fn new(position: u16, proxy: Option<OutboundProxy>) -> Self {
        let endpoint = proxy
            .as_ref()
            .filter(|proxy| !proxy.is_blocked())
            .map(OutboundProxy::dial_endpoint);
        Self {
            proxy,
            position,
            endpoint,
            _in_flight: None,
            possibly_sent: Arc::default(),
        }
    }

    #[must_use]
    pub const fn proxy(&self) -> Option<&OutboundProxy> {
        self.proxy.as_ref()
    }

    #[must_use]
    pub const fn position(&self) -> u16 {
        self.position
    }

    #[must_use]
    pub const fn endpoint(&self) -> Option<&ProxyEndpoint> {
        self.endpoint.as_ref()
    }

    pub fn mark_possibly_sent(&self) {
        self.possibly_sent.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn possibly_sent(&self) -> bool {
        self.possibly_sent.load(Ordering::Acquire)
    }
}

impl CodexBackendClient {
    /// 复用同一账号 client 构建路径，并在传输间保留该 attempt 的发送标记
    pub fn for_account_egress(
        &self,
        account: &ProviderAccount,
        assignment: &EgressAssignment,
    ) -> Result<Self, CodexClientError> {
        self.for_account_proxy(
            account,
            assignment.proxy(),
            Some(Arc::clone(&assignment.possibly_sent)),
        )
    }
}

/// 失败处理使用实际拨号的代理，维护请求没有生成租约
#[derive(Debug, Clone, Copy)]
pub enum EgressUse<'a> {
    Lease(&'a EgressAssignment),
    Fixed(Option<&'a OutboundProxy>),
}

impl<'a> EgressUse<'a> {
    #[must_use]
    pub const fn proxy(self) -> Option<&'a OutboundProxy> {
        match self {
            Self::Lease(assignment) => assignment.proxy(),
            Self::Fixed(proxy) => proxy,
        }
    }
}

#[derive(Debug, Default)]
#[non_exhaustive]
pub struct EgressPlanner {}

impl EgressPlanner {
    #[must_use]
    pub fn new() -> Self {
        Self {}
    }

    /// 选号和传输反馈共用本进程的出口状态与钉住容量
    #[must_use]
    pub fn shared() -> &'static Self {
        static PLANNER: LazyLock<EgressPlanner> = LazyLock::new(EgressPlanner::new);
        &PLANNER
    }

    /// 接收租约的并发池与上限，尝试上下文提供排除端点匹配及请求截止时间
    pub fn select(
        &self,
        account: &ProviderAccount,
        _capacity: (ProviderConcurrencyPool, AccountConcurrency),
        _hints: &EgressHints<'_>,
        _attempt: &AttemptContext,
        _locator: Option<&dyn EgressContinuationLocator>,
    ) -> Result<EgressAssignment, Box<ProviderError>> {
        Ok(EgressAssignment::primary(account))
    }

    /// 反馈已确认的实际代理 TCP 拨号不可达，固定出口没有请求钉住状态
    pub fn record_unreachable(
        &self,
        _account: &ProviderAccount,
        _request_id: Option<&ModelRequestId>,
        _egress: EgressUse<'_>,
    ) {
    }

    /// 成功反馈绑定取得分配时的冷却代次
    pub fn record_success(&self, _account: &ProviderAccount, _assignment: &EgressAssignment) {}
}
