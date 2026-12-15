//! 进程内 SDK 替身：保持原插件业务代码使用的同名类型与调用方式

pub use gateway_plugin_sdk::{ErrorCode, PluginFault, SendState, call};

pub mod client {
    use std::{sync::Arc, time::Duration};

    use gateway_fleet_kit::{FleetHost, HttpCall, HttpReply, HttpRoute};
    use gateway_plugin_sdk::{
        ErrorCode, PluginFault,
        call::{
            host as wire,
            middleware::{self, http::Version},
        },
    };
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    const DEFAULT_TIMEOUT: Duration = Duration::from_millis(120_000);
    const MAXIMUM_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

    /// RPC 的空控制对象，不使用会编码为 `null` 的 Rust 单元类型
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Empty {}

    /// 宿主回调失败；保留原 SDK 的 `into_plugin_fault` 转换入口
    #[derive(Clone)]
    pub struct CallError {
        fault: PluginFault,
    }

    impl CallError {
        #[must_use]
        pub fn into_plugin_fault(self) -> PluginFault {
            self.fault
        }
    }

    /// 调用上下文；管理调用与协议运行不依赖插件会话
    #[derive(Debug, Clone, Copy)]
    pub struct CallContext {
        pub timeout_ms: u64,
    }

    /// 宿主回调结果；不实现 `Debug`，避免载荷进入普通诊断
    pub struct HostReply {
        pub result: Value,
        pub payload: Vec<u8>,
    }

    /// 绑定宿主端口的回调客户端
    #[derive(Clone)]
    pub struct HostClient {
        host: Arc<dyn FleetHost>,
        deadline: Option<tokio::time::Instant>,
    }

    impl HostClient {
        #[must_use]
        pub fn new(host: Arc<dyn FleetHost>) -> Self {
            Self {
                host,
                deadline: None,
            }
        }

        #[must_use]
        pub(crate) fn with_budget(&self, budget: Duration) -> Self {
            let mut client = self.clone();
            client.deadline = tokio::time::Instant::now().checked_add(budget);
            client
        }

        fn remaining(&self) -> Result<Duration, PluginFault> {
            let Some(deadline) = self.deadline else {
                return Ok(DEFAULT_TIMEOUT);
            };
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                Err(timeout_fault())
            } else {
                Ok(remaining)
            }
        }

        pub async fn call(
            &self,
            method: impl Into<String>,
            params: Value,
            payload: Vec<u8>,
        ) -> Result<HostReply, CallError> {
            let budget = self.remaining().map_err(|fault| CallError { fault })?;
            let method = method.into();
            let result =
                tokio::time::timeout(budget, self.host.call(&method, params, payload)).await;
            match result {
                Ok(Ok((result, payload))) => Ok(HostReply { result, payload }),
                Ok(Err(fault)) => Err(CallError { fault }),
                Err(_) => Err(CallError {
                    fault: timeout_fault(),
                }),
            }
        }

        /// 以内部主体调用网关自身的管理接口
        pub async fn dispatch_http(
            &self,
            request: HttpRequest,
        ) -> Result<HttpResponse, PluginFault> {
            let budget = self.remaining()?;
            let headers = request
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect();
            let timeout = request.timeout_ms.map_or(budget, |milliseconds| {
                Duration::from_millis(milliseconds).min(budget)
            });
            let reply = self
                .host
                .admin_http(
                    &request.method,
                    &request.uri,
                    headers,
                    request.body.into_bytes(),
                    timeout,
                )
                .await?;
            Ok(HttpResponse {
                status: reply.status,
                version: request.version,
                headers: reply
                    .headers
                    .into_iter()
                    .map(|(name, value)| middleware::MiddlewareHeader { name, value })
                    .collect(),
                body: HttpBody::from_bytes(reply.body),
            })
        }

        /// 直连出站（代理池与公网）
        pub async fn http(
            &self,
            request: wire::HttpRequest,
            body: Vec<u8>,
        ) -> Result<HostHttpResponse, PluginFault> {
            let timeout = self.remaining()?;
            let call = HttpCall {
                method: request.method,
                url: request.url,
                headers: request.headers,
                body,
                timeout,
                maximum_response_bytes: MAXIMUM_RESPONSE_BYTES,
            };
            let reply = self.host.http(HttpRoute::Direct, call).await?;
            HostHttpResponse::from_reply(reply)
        }

        /// 经指定账号绑定的固定出口出站
        pub async fn account_http(
            &self,
            request: wire::AccountHttpRequest,
            body: Vec<u8>,
        ) -> Result<HostHttpResponse, PluginFault> {
            let timeout = self.remaining()?;
            let call = HttpCall {
                method: request.request.method,
                url: request.request.url,
                headers: request.request.headers,
                body,
                timeout,
                maximum_response_bytes: MAXIMUM_RESPONSE_BYTES,
            };
            let reply = self
                .host
                .http(
                    HttpRoute::Account {
                        account_id: request.account_id,
                        credential_revision: Some(request.credential_revision),
                    },
                    call,
                )
                .await?;
            HostHttpResponse::from_reply(reply)
        }
    }

    fn timeout_fault() -> PluginFault {
        PluginFault::new(ErrorCode::Timeout, "host callback timed out")
    }

    /// 完整缓冲的 HTTP 响应；不实现 `Debug`，避免响应头与正文进入日志
    pub struct HostHttpResponse {
        pub status: u16,
        pub http_version: String,
        pub headers: Vec<(String, Vec<u8>)>,
        pub body: HostHttpBody,
    }

    impl HostHttpResponse {
        fn from_reply(reply: HttpReply) -> Result<Self, PluginFault> {
            if reply.body.len() > MAXIMUM_RESPONSE_BYTES {
                return Err(PluginFault::new(ErrorCode::Capacity, "宿主响应过大"));
            }
            Ok(Self {
                status: reply.status,
                http_version: "HTTP/1.1".into(),
                headers: reply.headers,
                body: HostHttpBody::new(reply.body),
            })
        }
    }

    /// 已完整读入内存的响应正文
    pub struct HostHttpBody {
        bytes: Option<Vec<u8>>,
    }

    impl HostHttpBody {
        fn new(bytes: Vec<u8>) -> Self {
            Self { bytes: Some(bytes) }
        }

        pub async fn read(&mut self) -> Result<Option<Vec<u8>>, PluginFault> {
            Ok(self.bytes.take())
        }

        pub async fn collect(mut self, maximum_bytes: usize) -> Result<Vec<u8>, PluginFault> {
            match self.bytes.take() {
                Some(bytes) if bytes.len() <= maximum_bytes => Ok(bytes),
                Some(_) => {
                    let _ = self.close().await;
                    Err(PluginFault::new(
                        ErrorCode::Capacity,
                        "HTTP body exceeds the collection limit",
                    ))
                }
                None => Ok(Vec::new()),
            }
        }

        pub async fn close(&mut self) -> Result<(), PluginFault> {
            self.bytes = None;
            Ok(())
        }
    }

    /// HTTP 数据帧；保持与原 SDK 一致的两种帧类型
    pub enum HttpFrame {
        Data(Vec<u8>),
        Trailers(Vec<middleware::MiddlewareHeader>),
    }

    /// 路由前 HTTP 正文；进程内直接保存在内存
    pub struct HttpBody {
        bytes: Option<Vec<u8>>,
        delivered: bool,
    }

    impl HttpBody {
        #[must_use]
        pub const fn empty() -> Self {
            Self {
                bytes: None,
                delivered: false,
            }
        }

        #[must_use]
        pub fn from_bytes(bytes: Vec<u8>) -> Self {
            Self {
                bytes: Some(bytes),
                delivered: false,
            }
        }

        pub async fn read(&mut self) -> Result<Option<HttpFrame>, PluginFault> {
            if self.delivered {
                return Ok(None);
            }
            self.delivered = true;
            Ok(Some(HttpFrame::Data(self.bytes.take().unwrap_or_default())))
        }

        pub async fn close(&mut self) -> Result<(), PluginFault> {
            self.bytes = None;
            self.delivered = true;
            Ok(())
        }

        fn into_bytes(mut self) -> Vec<u8> {
            self.bytes.take().unwrap_or_default()
        }
    }

    /// 管理请求的 HTTP 形状
    pub struct HttpRequest {
        pub settings: Value,
        pub method: String,
        pub uri: String,
        pub version: Version,
        pub headers: Vec<middleware::MiddlewareHeader>,
        pub timeout_ms: Option<u64>,
        pub body: HttpBody,
    }

    /// 管理请求的 HTTP 响应形状
    pub struct HttpResponse {
        pub status: u16,
        pub version: Version,
        pub headers: Vec<middleware::MiddlewareHeader>,
        pub body: HttpBody,
    }

    /// 业务请求、宿主上下文与宿主客户端；不实现内容型 `Debug`
    pub struct TypedCall<P> {
        pub request: P,
        pub payload: Vec<u8>,
        pub context: CallContext,
        pub host: HostClient,
    }

    /// 类型化成功结果
    pub struct TypedReply<R> {
        pub result: R,
        pub payload: Vec<u8>,
    }

    impl<R> TypedReply<R> {
        #[must_use]
        pub const fn new(result: R) -> Self {
            Self {
                result,
                payload: Vec::new(),
            }
        }

        #[must_use]
        pub fn with_payload(mut self, payload: Vec<u8>) -> Self {
            self.payload = payload;
            self
        }
    }
}
