//! 进程内账号运维宿主适配：承载插件宿主回调、管理自调用、出站 HTTP 与文档存储

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::{
        AdminError, AdminErrorKind, MutationActor, MutationContext, Revision,
        accounts::AccountRecord,
        provider_credentials::{
            PreparedCredentialCreate, PreparedCredentialRotationFacts, PreparedPluginAccountSave,
            ProviderDocument,
        },
    },
    ports::{
        fleet::{FleetRecord, FleetStore},
        plugin_accounts::PluginAccountAccess,
        provider::ProviderAdminRegistry,
    },
};
use gateway_core::{
    account::{
        CredentialState, OpaqueProviderData, OutboundProxy, ProviderAccountId,
        ProviderAccountIdentity,
    },
    diagnostics::{body_fingerprint, diagnostic_json},
    engine::middleware::{MiddlewareError, http as core},
    error::{GatewayError, GatewayErrorKind},
    lifecycle::CancellationToken,
    routing::ProviderKind,
    upstream::UpstreamSendState,
};
use gateway_fleet_kit::{Doc, Fault, FleetHost, HttpCall, HttpReply, HttpRoute};
use gateway_host::outbound::{HttpClient, HttpError, HttpErrorKind, HttpRequest, NetworkPolicy};
use gateway_plugin_sdk::{
    ErrorCode, SendState,
    call::host::{
        self as wire, AuthCredential, AuthGetRequest, AuthRuntimeAccount, AuthSaveRequest,
        AuthSaveResult, CredentialFacts, LogLevel, LogRequest, LogResult, StateGetRequest,
        StateGetResult, StatePutRequest, StatePutResult, StateRecord,
    },
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri, Version};
use http_body_util::{BodyExt as _, Full};
use serde_json::{Value, json};

const REAUTH_NAMESPACE: &str = "reauth-manager";
const REAUTH_COLLECTION: &str = "reauth";
const STATE_SCHEMA_VERSION: u32 = 1;
const PLUGIN_INSTANCE_ID: &str = "fleet";
const MAXIMUM_ADMIN_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAXIMUM_LOG_INPUT_BYTES: usize = 8 * 1024;
const MAXIMUM_LOG_EVENT_BYTES: usize = 64;
const MAXIMUM_LOG_FIELDS: usize = 32;
const HTTP_CHUNK_BYTES: usize = 64 * 1024;

/// 进程内宿主适配：与插件宿主回调同名同义，但直接使用网关服务端口
pub(crate) struct NativeHost {
    store: Arc<dyn FleetStore>,
    accounts: Arc<dyn PluginAccountAccess>,
    providers: ProviderAdminRegistry,
    dispatcher: Weak<dyn core::Dispatcher>,
    http: Arc<HttpClient>,
    network: NetworkPolicy,
    data_dir: PathBuf,
}

impl NativeHost {
    pub(crate) fn new(
        store: Arc<dyn FleetStore>,
        accounts: Arc<dyn PluginAccountAccess>,
        providers: ProviderAdminRegistry,
        dispatcher: Weak<dyn core::Dispatcher>,
        http: Arc<HttpClient>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            store,
            accounts,
            providers,
            dispatcher,
            http,
            network: NetworkPolicy::unrestricted(),
            data_dir,
        }
    }

    async fn state_get(&self, params: Value, payload: &[u8]) -> Result<(Value, Vec<u8>), Fault> {
        if !payload.is_empty() {
            return Err(invalid_fault("状态读取不接受二进制载荷"));
        }
        let request: StateGetRequest =
            serde_json::from_value(params).map_err(|_| invalid_fault("状态读取参数无效"))?;
        let collection = collection_for(&request.namespace);
        let record = self
            .store
            .get(collection, &request.key)
            .await
            .map_err(admin_fault)?
            .map(|record| StateRecord {
                value: record.value,
                version: record.version,
                schema_version: STATE_SCHEMA_VERSION,
            });
        let result = serde_json::to_value(StateGetResult { record })
            .map_err(|_| Fault::new(ErrorCode::Fault, "状态响应编码失败"))?;
        Ok((result, Vec::new()))
    }

    async fn state_put(&self, params: Value, payload: &[u8]) -> Result<(Value, Vec<u8>), Fault> {
        if !payload.is_empty() {
            return Err(invalid_fault("状态写入不接受二进制载荷"));
        }
        let request: StatePutRequest =
            serde_json::from_value(params).map_err(|_| invalid_fault("状态写入参数无效"))?;
        let collection = collection_for(&request.namespace);
        let version = self
            .store
            .put(
                collection,
                &request.key,
                request.value,
                request.expected_version,
            )
            .await
            .map_err(admin_fault)?;
        let result = serde_json::to_value(StatePutResult { version })
            .map_err(|_| Fault::new(ErrorCode::Fault, "状态响应编码失败"))?;
        Ok((result, Vec::new()))
    }

    async fn auth_get(&self, params: Value, payload: &[u8]) -> Result<(Value, Vec<u8>), Fault> {
        require_empty_params(&params)?;
        let request: AuthGetRequest = decode_payload(payload)?;
        let account_id = ProviderAccountId::new(request.account_id)
            .map_err(|_| invalid_fault("账号标识无效"))?;
        let credential = self
            .accounts
            .get_credential(&account_id)
            .await
            .map_err(admin_fault)?;
        let account = credential.account;
        let result = AuthCredential {
            account_id: account.id.clone(),
            provider_id: account.provider_kind.as_str().to_owned(),
            credential_revision: account.credential_revision.get(),
            facts: credential_facts(account, credential.provider_material),
        };
        encode_payload(&result)
    }

    async fn auth_get_runtime(
        &self,
        params: Value,
        payload: &[u8],
    ) -> Result<(Value, Vec<u8>), Fault> {
        require_empty_params(&params)?;
        let request: AuthGetRequest = decode_payload(payload)?;
        let account_id = ProviderAccountId::new(request.account_id)
            .map_err(|_| invalid_fault("账号标识无效"))?;
        let account = self
            .accounts
            .get_runtime(&account_id)
            .await
            .map_err(admin_fault)?;
        encode_payload(&runtime_account(&account))
    }

    async fn auth_save(&self, params: Value, payload: &[u8]) -> Result<(Value, Vec<u8>), Fault> {
        require_empty_params(&params)?;
        let request: AuthSaveRequest = decode_payload(payload)?;
        let prepared = match request {
            AuthSaveRequest::Create { provider_id, facts } => {
                let provider = ProviderKind::new(provider_id)
                    .map_err(|_| invalid_fault("Provider 标识无效"))?;
                PreparedPluginAccountSave::Create(prepare_create(provider, facts)?)
            }
            AuthSaveRequest::Replace {
                account_id,
                credential_revision,
                facts,
            } => {
                let account_id = ProviderAccountId::new(account_id)
                    .map_err(|_| invalid_fault("账号标识无效"))?;
                let account = self
                    .accounts
                    .get_runtime(&account_id)
                    .await
                    .map_err(admin_fault)?;
                PreparedPluginAccountSave::Replace {
                    authentication_kind: facts.authentication_kind.clone(),
                    facts: prepare_replace(
                        account.provider_kind,
                        account_id,
                        credential_revision,
                        facts,
                    )?,
                }
            }
        };
        let context = MutationContext {
            actor: MutationActor::System,
            request_id: format!("fleet:call:{}", uuid::Uuid::now_v7()),
        };
        let saved = self
            .accounts
            .save(prepared, &context)
            .await
            .map_err(admin_fault)?;
        encode_payload(&AuthSaveResult {
            account_id: saved.account_id.as_str().to_owned(),
            credential_revision: saved.credential_revision.get(),
        })
    }

    fn log(&self, params: Value, payload: &[u8]) -> Result<(Value, Vec<u8>), Fault> {
        if !payload.is_empty() {
            return Err(invalid_fault("日志回调不接受二进制载荷"));
        }
        let encoded_len = serde_json::to_vec(&params)
            .map_err(|_| invalid_fault("日志参数无效"))?
            .len();
        if encoded_len > MAXIMUM_LOG_INPUT_BYTES {
            return Err(invalid_fault("日志参数过大"));
        }
        let request: LogRequest =
            serde_json::from_value(params).map_err(|_| invalid_fault("日志参数无效"))?;
        if request.event.is_empty()
            || request.event.len() > MAXIMUM_LOG_EVENT_BYTES
            || !request
                .event
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || request.fields.len() > MAXIMUM_LOG_FIELDS
        {
            return Err(invalid_fault("日志事件或字段无效"));
        }
        let fields = diagnostic_json(
            &serde_json::to_value(request.fields).map_err(|_| invalid_fault("日志字段无效"))?,
        );
        let event = body_fingerprint(request.event.as_bytes());
        macro_rules! record {
            ($level:expr) => {{
                tracing::event!(
                    target: "gateway_fleet",
                    $level,
                    plugin_id = "fleet",
                    event = %event,
                    fields = %fields,
                    "账号运维事件"
                );
            }};
        }
        match request.level {
            LogLevel::Debug => record!(tracing::Level::DEBUG),
            LogLevel::Info => record!(tracing::Level::INFO),
            LogLevel::Warn => record!(tracing::Level::WARN),
            LogLevel::Error => record!(tracing::Level::ERROR),
        }
        let result = serde_json::to_value(LogResult { recorded: true })
            .map_err(|_| Fault::new(ErrorCode::Fault, "日志响应编码失败"))?;
        Ok((result, Vec::new()))
    }

    async fn route_proxy(&self, route: HttpRoute) -> Result<Option<OutboundProxy>, Fault> {
        match route {
            HttpRoute::Direct => Ok(None),
            HttpRoute::Account {
                account_id,
                credential_revision,
            } => {
                let id = ProviderAccountId::new(account_id)
                    .map_err(|_| invalid_fault("账号标识无效"))?;
                let expected = credential_revision
                    .map(Revision::new)
                    .transpose()
                    .map_err(|_| invalid_fault("账号凭据版本无效"))?;
                let account = self.accounts.get_runtime(&id).await.map_err(admin_fault)?;
                if !account.enabled {
                    return Err(Fault::new(
                        ErrorCode::PermissionDenied,
                        "账号未启用，不能发起出站请求",
                    ));
                }
                if let Some(expected) = expected
                    && account.credential_revision != expected
                {
                    return Err(Fault::new(ErrorCode::Conflict, "账号凭据版本已变化"));
                }
                let proxy = account.effective_outbound_proxy();
                if account.egress_declared && proxy.is_none_or(OutboundProxy::is_blocked) {
                    return Err(Fault::new(ErrorCode::Conflict, "账号主出口不可用"));
                }
                Ok(proxy.cloned())
            }
        }
    }
}

#[async_trait]
impl FleetHost for NativeHost {
    async fn oauth_client_profile(&self, provider: &str) -> Result<Value, Fault> {
        let kind = ProviderKind::new(provider).map_err(|_| invalid_fault("Provider 标识无效"))?;
        let provider = self
            .providers
            .require(&kind)
            .map_err(|_| invalid_fault("Provider 未注册"))?;
        provider
            .oauth_client_profile()
            .await
            .map(|profile| Value::Object(profile.into_inner()))
            .map_err(|_| Fault::new(ErrorCode::Fault, "读取 OAuth 客户端配置失败"))
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        payload: Vec<u8>,
    ) -> Result<(Value, Vec<u8>), Fault> {
        match method {
            wire::STATE_GET => self.state_get(params, &payload).await,
            wire::STATE_PUT => self.state_put(params, &payload).await,
            wire::AUTH_GET => self.auth_get(params, &payload).await,
            wire::AUTH_GET_RUNTIME => self.auth_get_runtime(params, &payload).await,
            wire::AUTH_SAVE => self.auth_save(params, &payload).await,
            wire::LOG => self.log(params, &payload),
            _ => Err(Fault::new(ErrorCode::Unsupported, "宿主回调不支持该方法")),
        }
    }

    async fn admin_http(
        &self,
        method: &str,
        uri: &str,
        headers: Vec<(String, Vec<u8>)>,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<HttpReply, Fault> {
        let dispatcher = self
            .dispatcher
            .upgrade()
            .ok_or_else(|| Fault::new(ErrorCode::Fault, "网关尚未就绪"))?;
        let method =
            Method::from_bytes(method.as_bytes()).map_err(|_| invalid_fault("管理请求方法无效"))?;
        let uri: Uri = uri.parse().map_err(|_| invalid_fault("管理请求地址无效"))?;
        if uri.scheme().is_some() || uri.authority().is_some() || !uri.path().starts_with('/') {
            return Err(invalid_fault("管理请求地址无效"));
        }
        let headers = build_headers(headers)?;
        let request_body = if body.is_empty() {
            core::empty_body()
        } else {
            Full::new(Bytes::from(body))
                .map_err(|never| -> Box<dyn std::error::Error + Send + Sync> { match never {} })
                .boxed_unsync()
        };
        let context = core::Context {
            plugin_instance_id: Some(PLUGIN_INSTANCE_ID.to_owned()),
            request_id: uuid::Uuid::now_v7().to_string(),
            call_id: uuid::Uuid::now_v7().to_string(),
            parent_call_id: None,
            extensions: gateway_core::engine::extensions::ExtensionCallScope::default(),
            plan: None,
            cancellation: CancellationToken::new(),
        };
        let mut request = core::Request::new(request_body);
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        *request.headers_mut() = headers;
        *request.version_mut() = Version::HTTP_11;
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let runtime = dispatcher
            .request_settings()
            .map(|settings| settings.replace_http_timeout(Some(timeout_ms), PLUGIN_INSTANCE_ID))
            .transpose()
            .map_err(|_| Fault::new(ErrorCode::Fault, "管理请求设置无效"))?;
        request.extensions_mut().insert(core::Settings {
            timeout: Some(timeout),
            runtime,
        });
        let response = dispatcher
            .dispatch(context, request)
            .await
            .map_err(|error| middleware_fault(&error))?;
        let (parts, mut body) = response.into_parts();
        let mut payload = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| sent_fault(ErrorCode::Upstream, "网关响应读取失败"))?;
            if let Ok(chunk) = frame.into_data() {
                if payload.len().saturating_add(chunk.len()) > MAXIMUM_ADMIN_RESPONSE_BYTES {
                    return Err(sent_fault(ErrorCode::Capacity, "网关响应超过大小上限"));
                }
                payload.extend_from_slice(&chunk);
            }
        }
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
            .collect();
        Ok(HttpReply {
            status: parts.status.as_u16(),
            headers,
            body: payload,
        })
    }

    async fn http(&self, route: HttpRoute, call: HttpCall) -> Result<HttpReply, Fault> {
        let proxy = self.route_proxy(route).await?;
        let HttpCall {
            method,
            url,
            headers,
            body,
            timeout,
            maximum_response_bytes,
        } = call;
        let request = HttpRequest {
            method,
            url,
            headers,
            maximum_body_bytes: body.len(),
            body,
        };
        let response = self
            .http
            .open(request, proxy.as_ref(), &self.network, timeout)
            .await
            .map_err(http_fault)?;
        let gateway_host::outbound::HttpResponse {
            status,
            headers,
            mut body,
            ..
        } = response;
        let mut payload = Vec::new();
        while let Some(chunk) = body.read(HTTP_CHUNK_BYTES).await.map_err(http_fault)? {
            if payload.len().saturating_add(chunk.len()) > maximum_response_bytes {
                return Err(sent_fault(ErrorCode::Capacity, "响应体超过大小上限"));
            }
            payload.extend_from_slice(&chunk);
        }
        Ok(HttpReply {
            status,
            headers,
            body: payload,
        })
    }

    async fn doc_get(&self, collection: &str, key: &str) -> Result<Option<Doc>, Fault> {
        let record = self.store.get(collection, key).await.map_err(admin_fault)?;
        Ok(record.map(doc_from_record))
    }

    async fn doc_put(
        &self,
        collection: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<u64, Fault> {
        self.store
            .put(collection, key, value, expected_version)
            .await
            .map_err(admin_fault)
    }

    async fn doc_set(&self, collection: &str, key: &str, value: Value) -> Result<u64, Fault> {
        self.store
            .set(collection, key, value)
            .await
            .map_err(admin_fault)
    }

    async fn doc_delete(&self, collection: &str, key: &str) -> Result<bool, Fault> {
        self.store
            .delete(collection, key)
            .await
            .map_err(admin_fault)
    }

    async fn doc_list(&self, collection: &str) -> Result<Vec<Doc>, Fault> {
        let records = self.store.list(collection).await.map_err(admin_fault)?;
        Ok(records.into_iter().map(doc_from_record).collect())
    }

    fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

fn collection_for(namespace: &str) -> &str {
    if namespace == REAUTH_NAMESPACE {
        REAUTH_COLLECTION
    } else {
        namespace
    }
}

fn require_empty_params(params: &Value) -> Result<(), Fault> {
    if *params == json!({}) {
        Ok(())
    } else {
        Err(invalid_fault("账号回调参数必须为空对象"))
    }
}

fn decode_payload<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T, Fault> {
    serde_json::from_slice(payload).map_err(|_| invalid_fault("账号回调载荷无效"))
}

fn encode_payload<T: serde::Serialize>(value: &T) -> Result<(Value, Vec<u8>), Fault> {
    let payload = serde_json::to_vec(value)
        .map_err(|_| Fault::new(ErrorCode::Fault, "账号回调响应编码失败"))?;
    Ok((json!({}), payload))
}

fn doc_from_record(record: FleetRecord) -> Doc {
    let updated_at_ms = u64::try_from(record.updated_at.timestamp_millis()).unwrap_or(0);
    Doc {
        key: record.key,
        value: record.value,
        version: record.version,
        updated_at_ms,
    }
}

fn build_headers(headers: Vec<(String, Vec<u8>)>) -> Result<HeaderMap, Fault> {
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid_fault("管理请求头无效"))?;
        let value = HeaderValue::from_bytes(&value).map_err(|_| invalid_fault("管理请求头无效"))?;
        result
            .try_append(name, value)
            .map_err(|_| invalid_fault("管理请求头无效"))?;
    }
    Ok(result)
}

fn prepare_create(
    provider_kind: ProviderKind,
    facts: CredentialFacts,
) -> Result<PreparedCredentialCreate, Fault> {
    validate_facts(&facts)?;
    Ok(PreparedCredentialCreate {
        preserve_catalog_etag: None,
        model_access: None,
        outbound_proxy: None,
        account_id: ProviderAccountId::new(format!("acct_{}", uuid::Uuid::now_v7().simple()))
            .map_err(|_| invalid_fault("账号标识无效"))?,
        provider_kind,
        name: facts.name,
        email: facts.email,
        upstream_user_id: facts.upstream_user_id,
        upstream_account_id: facts.upstream_account_id,
        plan_type: facts.plan_type,
        authentication_kind: facts.authentication_kind,
        provider_material: ProviderDocument::new(OpaqueProviderData::new(facts.material)),
        has_refresh_token: facts.has_refresh_token,
        access_token_expires_at: credential_timestamp(facts.access_token_expires_at_ms)?,
        next_refresh_at: credential_timestamp(facts.next_refresh_at_ms)?,
        enabled: true,
        credential_state: CredentialState::Ready,
        credential_observed_at: Utc::now(),
    })
}

fn prepare_replace(
    provider_kind: ProviderKind,
    account_id: ProviderAccountId,
    credential_revision: u64,
    facts: CredentialFacts,
) -> Result<PreparedCredentialRotationFacts, Fault> {
    validate_facts(&facts)?;
    Ok(PreparedCredentialRotationFacts {
        account_id,
        provider_kind,
        expected_credential_revision: Revision::new(credential_revision)
            .map_err(|_| invalid_fault("账号凭据版本无效"))?,
        replacement_identity: facts
            .upstream_user_id
            .clone()
            .map(|user| ProviderAccountIdentity::new(user, facts.upstream_account_id.clone())),
        name: facts.name,
        email: facts.email,
        plan_type: facts.plan_type,
        preserve_profile: false,
        preserve_catalog_etag: None,
        preserve_credential_state: false,
        preserve_access_token_expiry: false,
        native_refresh_plan: None,
        provider_material: ProviderDocument::new(OpaqueProviderData::new(facts.material)),
        has_refresh_token: facts.has_refresh_token,
        access_token_expires_at: credential_timestamp(facts.access_token_expires_at_ms)?,
        next_refresh_at: credential_timestamp(facts.next_refresh_at_ms)?,
    })
}

fn runtime_account(account: &AccountRecord) -> AuthRuntimeAccount {
    AuthRuntimeAccount {
        account_id: account.id.clone(),
        provider_id: account.provider_kind.as_str().to_owned(),
        credential_revision: account.credential_revision.get(),
        name: account.name.clone(),
        email: account.email.clone(),
        upstream_user_id: account.upstream_user_id.clone(),
        upstream_account_id: account.upstream_account_id.clone(),
        plan_type: account.plan_type.clone(),
        authentication_kind: account.authentication_kind.clone(),
        enabled: account.enabled,
        credential_state: account.credential_state.as_str().to_owned(),
        has_refresh_token: account.has_refresh_token,
        access_token_expires_at_ms: account
            .access_token_expires_at
            .map(|value| value.timestamp_millis()),
        next_refresh_at_ms: account
            .next_refresh_at
            .map(|value| value.timestamp_millis()),
    }
}

fn credential_facts(account: AccountRecord, material: ProviderDocument) -> CredentialFacts {
    CredentialFacts {
        name: account.name,
        authentication_kind: account.authentication_kind,
        material: material.into_provider_data().into_inner(),
        email: account.email,
        upstream_user_id: account.upstream_user_id,
        upstream_account_id: account.upstream_account_id,
        plan_type: account.plan_type,
        has_refresh_token: account.has_refresh_token,
        access_token_expires_at_ms: account
            .access_token_expires_at
            .map(|value| value.timestamp_millis()),
        next_refresh_at_ms: account
            .next_refresh_at
            .map(|value| value.timestamp_millis()),
    }
}

fn validate_facts(facts: &CredentialFacts) -> Result<(), Fault> {
    let valid_text = |value: &str, maximum: usize| {
        !value.trim().is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
    };
    if !valid_text(&facts.name, 200)
        || !valid_text(&facts.authentication_kind, 64)
        || [
            &facts.email,
            &facts.upstream_user_id,
            &facts.upstream_account_id,
            &facts.plan_type,
        ]
        .into_iter()
        .flatten()
        .any(|value| !valid_text(value, 1024))
        || facts.material.is_empty()
    {
        return Err(invalid_fault("账号凭据事实无效"));
    }
    Ok(())
}

fn credential_timestamp(value: Option<i64>) -> Result<Option<DateTime<Utc>>, Fault> {
    value
        .map(|value| {
            DateTime::from_timestamp_millis(value).ok_or_else(|| invalid_fault("账号时间戳无效"))
        })
        .transpose()
}

fn admin_fault(error: AdminError) -> Fault {
    let code = match error.kind() {
        AdminErrorKind::Invalid => ErrorCode::InvalidInput,
        AdminErrorKind::Unauthorized | AdminErrorKind::Forbidden => ErrorCode::PermissionDenied,
        AdminErrorKind::NotFound => ErrorCode::Rejected,
        AdminErrorKind::Conflict => ErrorCode::Conflict,
        AdminErrorKind::RateLimited => ErrorCode::Capacity,
        AdminErrorKind::UpstreamResultUnknown => ErrorCode::Uncertain,
        AdminErrorKind::BadGateway => ErrorCode::Upstream,
        AdminErrorKind::Unavailable | AdminErrorKind::Internal => ErrorCode::Fault,
    };
    Fault::new(code, error.message())
}

fn middleware_fault(error: &MiddlewareError) -> Fault {
    match error {
        MiddlewareError::Rejected => Fault::new(ErrorCode::Rejected, "网关拒绝了该管理请求"),
        MiddlewareError::InvalidState => Fault::new(ErrorCode::Conflict, "网关管理状态无效"),
        MiddlewareError::Fault => Fault::new(ErrorCode::Fault, "网关管理服务内部错误"),
        MiddlewareError::Gateway(error) => gateway_fault(error),
        MiddlewareError::Engine(error) => gateway_fault(
            &gateway_core::engine::execution::gateway_error_from_engine(error),
        ),
        MiddlewareError::Provider(error) => {
            let gateway = GatewayError::from_provider(error);
            let mut fault = gateway_fault(&gateway);
            fault.send_state = send_state(error.send_state());
            fault.http_status = error.upstream_status();
            fault
        }
        MiddlewareError::Remote { rejected, .. } => {
            if *rejected {
                Fault::new(ErrorCode::Rejected, "网关拒绝了该管理请求")
            } else {
                Fault::new(ErrorCode::Fault, "网关管理请求失败")
            }
        }
    }
}

fn gateway_fault(error: &GatewayError) -> Fault {
    let (code, message) = match error.kind() {
        GatewayErrorKind::InvalidRequest | GatewayErrorKind::MessageTooBig => {
            (ErrorCode::InvalidInput, "管理请求无效")
        }
        GatewayErrorKind::Unsupported | GatewayErrorKind::ModelNotFound => {
            (ErrorCode::Unsupported, "网关不支持该管理请求")
        }
        GatewayErrorKind::Unauthorized => (ErrorCode::PermissionDenied, "管理请求未授权"),
        GatewayErrorKind::PolicyDenied => (ErrorCode::Rejected, "管理请求被策略拒绝"),
        GatewayErrorKind::AccountCapacityUnavailable
        | GatewayErrorKind::MiddlewareCapacityUnavailable
        | GatewayErrorKind::ConcurrencyQueueFull
        | GatewayErrorKind::ConcurrencyQueueTimeout
        | GatewayErrorKind::RateLimited
        | GatewayErrorKind::QuotaExhausted
        | GatewayErrorKind::AccountPoolQuotaExhausted
        | GatewayErrorKind::KeyRateLimited
        | GatewayErrorKind::KeyConcurrencyLimited
        | GatewayErrorKind::BudgetExhausted
        | GatewayErrorKind::NoAvailableProvider => (ErrorCode::Capacity, "网关管理容量不足"),
        GatewayErrorKind::Timeout => (ErrorCode::Timeout, "网关管理请求超时"),
        GatewayErrorKind::Cancelled => (ErrorCode::Cancelled, "网关管理请求已取消"),
        GatewayErrorKind::UpstreamUnavailable
        | GatewayErrorKind::ProviderInfrastructureUnavailable => {
            (ErrorCode::Upstream, "网关管理服务暂不可用")
        }
        _ => (ErrorCode::Fault, "网关管理请求失败"),
    };
    let mut fault = Fault::new(code, message);
    fault.details = Some(json!({"kind": error.kind().as_str()}));
    fault
}

fn http_fault(error: HttpError) -> Fault {
    tracing::warn!(
        reason = error.reason(),
        kind = ?error.kind(),
        send_state = ?error.send_state,
        "运维模块 HTTP 请求失败"
    );
    let (code, message) = match error.kind() {
        HttpErrorKind::InvalidRequest => (ErrorCode::InvalidInput, "网络请求参数无效"),
        HttpErrorKind::AddressDenied => (
            ErrorCode::PermissionDenied,
            "目标地址被安全策略拦截，请检查宿主 DNS 或代理设置",
        ),
        HttpErrorKind::Dns => (ErrorCode::Upstream, "域名解析失败，请检查宿主 DNS"),
        HttpErrorKind::Timeout => (ErrorCode::Timeout, "网络请求超时，请稍后重试"),
        HttpErrorKind::Transport => (ErrorCode::Upstream, "无法连接目标网站，请检查网络或代理"),
        HttpErrorKind::Capacity => (ErrorCode::Capacity, "网络请求繁忙，请稍后重试"),
        HttpErrorKind::Response => (ErrorCode::Upstream, "目标网站响应读取失败"),
    };
    let mut fault = Fault::new(code, message);
    fault.details = Some(json!({
        "kind": error.kind(),
        "reason": error.reason(),
    }));
    fault.send_state = send_state(error.send_state);
    fault
}

fn send_state(state: UpstreamSendState) -> SendState {
    match state {
        UpstreamSendState::NotSent => SendState::NotSent,
        UpstreamSendState::Sent => SendState::Sent,
        UpstreamSendState::Ambiguous => SendState::Ambiguous,
    }
}

fn sent_fault(code: ErrorCode, message: &'static str) -> Fault {
    let mut fault = Fault::new(code, message);
    fault.send_state = SendState::Sent;
    fault
}

fn invalid_fault(message: &'static str) -> Fault {
    Fault::new(ErrorCode::InvalidInput, message)
}
