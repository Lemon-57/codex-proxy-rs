//! 账号的附加出口及其运行时投影

use std::sync::Arc;

use crate::upstream::ProxyEndpoint;

use super::OutboundProxy;

/// 附加出口的容量独立于主出口，拨号端点从代理配置派生
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressMember {
    position: u16,
    proxy: OutboundProxy,
    endpoint: ProxyEndpoint,
}

impl EgressMember {
    #[must_use]
    pub fn new(position: u16, proxy: OutboundProxy) -> Self {
        let endpoint = proxy.dial_endpoint();
        Self {
            position,
            proxy: proxy.with_max_websocket_connections(0),
            endpoint,
        }
    }

    #[must_use]
    pub const fn position(&self) -> u16 {
        self.position
    }

    #[must_use]
    pub const fn proxy(&self) -> &OutboundProxy {
        &self.proxy
    }

    #[must_use]
    pub const fn endpoint(&self) -> &ProxyEndpoint {
        &self.endpoint
    }
}

/// 关闭附加出口选路时，组声明仍保留用于阻止主出口缺失时退回部署默认出口
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressGroup {
    pub declared: bool,
    pub members: Arc<[EgressMember]>,
}
